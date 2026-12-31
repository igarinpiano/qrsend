//! Sender spool: the fully packed session on disk, so it can be streamed
//! forever (and resumed later) without re-reading or re-compressing inputs.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use qrsend_core::crypto::{self, DeviceIdentity, DevicePublic};
use qrsend_core::frame::FLAG_ENCRYPTED;
use qrsend_core::manifest::{Body, Kind, MANIFEST_VERSION, Manifest, MetaEnvelope, session_hex};
use qrsend_core::payload::{BodyHasher, PackOptions, Packed, Packer};
use qrsend_core::sender::{LayoutError, SegmentSource, SessionLayout};
use serde::{Deserialize, Serialize};

use crate::collect::{Item, Source};
use crate::{paths, util};

/// How long a spool is kept, to be sent again.
pub const MAX_AGE_SECS: i64 = 14 * 24 * 3600;

/// A spool in the making that nothing was written to for this long is one
/// whose `send` was interrupted.
const STALE_TMP_SECS: i64 = 24 * 3600;

/// The file in a spool that says it is not to be kept (`send --no-keep`),
/// and which process will remove it when it is done sending.
pub const NOT_KEPT: &str = "not-kept";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolInfo {
    pub session_id: u32,
    pub flags: u8,
    pub seg_shift: u8,
    pub meta_len: u32,
    pub body_len: u64,
    pub created: i64,
    pub summary: String,
    #[serde(default)]
    pub recipients: Vec<String>,
}

pub struct Spool {
    pub dir: PathBuf,
    pub info: SpoolInfo,
}

pub enum Content {
    Text(String),
    Items(Vec<Item>),
}

pub struct SpoolOptions<'a> {
    pub seg_shift: u8,
    pub pack: PackOptions,
    pub sender_name: Option<String>,
    /// Encrypt to these devices (empty = unencrypted).
    pub recipients: Vec<DevicePublic>,
    /// Sign the manifest with this identity.
    pub signer: Option<&'a DeviceIdentity>,
}

fn pack<W: Write>(w: W, content: Content, opts: PackOptions) -> Result<(W, Packed)> {
    Ok(match content {
        Content::Text(text) => Packer::text(w, &text, opts)?,
        Content::Items(items) => {
            let mut packer = Packer::new(w, opts)?;
            for item in items {
                match item.source {
                    None => packer.add_dir(&item.rel, item.mtime),
                    Some(Source::Stdin) => {
                        packer.add_file(&item.rel, &mut io::stdin().lock(), None, None, None)?;
                    }
                    Some(Source::File(path)) => {
                        let mut f = File::open(&path)
                            .with_context(|| format!("cannot open {}", path.display()))?;
                        packer
                            .add_file(&item.rel, &mut f, item.size, item.mode, item.mtime)
                            .with_context(|| format!("cannot read {}", path.display()))?;
                    }
                }
            }
            packer.finish()?
        }
    })
}

fn new_session_id() -> u32 {
    loop {
        let id: u32 = rand::random();
        if id != 0 && !paths::spools_dir().join(session_hex(id)).exists() {
            return id;
        }
    }
}

fn summary(manifest: &Manifest) -> String {
    match manifest.kind {
        Kind::Text => format!("text ({})", util::human_bytes(manifest.body.plain_length)),
        Kind::Files => {
            let files = manifest.file_count();
            let first = manifest
                .entries
                .iter()
                .find(|e| !e.path.contains('/'))
                .map_or("?".into(), |e| util::printable(&e.path));
            let tops = manifest
                .entries
                .iter()
                .filter(|e| !e.path.contains('/'))
                .count();
            let what = if tops > 1 {
                format!("{first} and {} more", tops - 1)
            } else {
                first
            };
            format!(
                "{what} ({files} file{}, {})",
                if files == 1 { "" } else { "s" },
                util::human_bytes(manifest.body.plain_length)
            )
        }
    }
}

impl Spool {
    pub fn create(content: Content, opts: &SpoolOptions) -> Result<Spool> {
        let root = paths::spools_dir();
        paths::create_private(&root)
            .with_context(|| format!("cannot create {}", root.display()))?;
        cleanup_old(&root);
        let session_id = new_session_id();
        let tmp = root.join(format!(".tmp-{}", session_hex(session_id)));
        paths::create_private(&tmp)?;
        let result = Self::build(&tmp, session_id, content, opts);
        if result.is_err() {
            let _ = fs::remove_dir_all(&tmp);
        }
        let info = result?;
        let dir = root.join(session_hex(session_id));
        fs::rename(&tmp, &dir)?;
        Ok(Spool { dir, info })
    }

    fn build(
        dir: &std::path::Path,
        session_id: u32,
        content: Content,
        opts: &SpoolOptions,
    ) -> Result<SpoolInfo> {
        let body_file = BufWriter::with_capacity(1 << 20, File::create(dir.join("body.bin"))?);
        let hasher = BodyHasher::new(body_file, opts.seg_shift);
        let (hasher, packed) = if opts.recipients.is_empty() {
            pack(hasher, content, opts.pack)?
        } else {
            let enc = crypto::encrypt_writer(hasher, &opts.recipients)?;
            let (enc, packed) = pack(enc, content, opts.pack)?;
            (enc.finish()?, packed)
        };
        let (_, digest) = hasher.finish()?;
        if digest.length.div_ceil(1 << opts.seg_shift) > qrsend_core::frame::MAX_U24 as u64 {
            bail!("transfer too large for the segment size");
        }
        let manifest = Manifest {
            qrsend: MANIFEST_VERSION,
            session: session_hex(session_id),
            kind: packed.kind,
            created: util::now(),
            sender_name: opts.sender_name.clone(),
            body: Body {
                length: digest.length,
                blake3: digest.blake3,
                segment_blake3: digest.segment_blake3,
                encoding: packed.encoding,
                plain_length: packed.plain_length,
            },
            entries: packed.entries,
        };
        let mut envelope = MetaEnvelope::from_manifest(&manifest)?;
        if let Some(signer) = opts.signer {
            envelope.signature = Some(signer.sign_meta(session_id, &envelope.manifest_z));
        }
        let mut meta = envelope.encode();
        let mut flags = 0;
        if !opts.recipients.is_empty() {
            meta = crypto::encrypt(&meta, &opts.recipients)?;
            flags |= FLAG_ENCRYPTED;
        }
        fs::write(dir.join("meta.bin"), &meta)?;
        let info = SpoolInfo {
            session_id,
            flags,
            seg_shift: opts.seg_shift,
            meta_len: meta.len() as u32,
            body_len: digest.length,
            created: manifest.created,
            summary: summary(&manifest),
            recipients: opts.recipients.iter().map(|r| r.name.clone()).collect(),
        };
        fs::write(dir.join("spool.json"), serde_json::to_vec_pretty(&info)?)?;
        Ok(info)
    }

    pub fn open(session_id: u32) -> Result<Spool> {
        let dir = paths::spools_dir().join(session_hex(session_id));
        let raw = fs::read(dir.join("spool.json")).with_context(|| {
            format!("no cached send session {} on this machine (it may have expired); send the files again", session_hex(session_id))
        })?;
        Ok(Spool {
            info: serde_json::from_slice(&raw)?,
            dir,
        })
    }

    pub fn list() -> Vec<Spool> {
        let mut out: Vec<Spool> = fs::read_dir(paths::spools_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let raw = fs::read(e.path().join("spool.json")).ok()?;
                Some(Spool {
                    info: serde_json::from_slice(&raw).ok()?,
                    dir: e.path(),
                })
            })
            .collect();
        out.sort_by_key(|s| s.info.created);
        out
    }

    /// The layout of this transfer in codes of `symbol_size` bytes, checked
    /// for the body segments that are sent (`only`, as for a resume).
    pub fn layout(&self, symbol_size: usize, only: Option<&[u32]>) -> Result<SessionLayout> {
        let layout = SessionLayout {
            session_id: self.info.session_id,
            flags: self.info.flags,
            seg_shift: self.info.seg_shift,
            meta_len: self.info.meta_len,
            body_len: self.info.body_len,
            symbol_size,
        };
        // (--qr-version and --ecc win over --density, so only they help when
        // they were given; with neither, a higher --density does.)
        const LARGER: &str = "use a larger --qr-version or a lower --ecc (they take precedence over \
                              --density), or a higher --density";
        match layout.check(only) {
            Ok(()) => Ok(layout),
            Err(LayoutError::MetaTooLarge) => {
                bail!("the file list is too large for codes of this QR size; {LARGER}")
            }
            Err(LayoutError::SegmentTooLarge) => bail!(
                "codes of this QR size carry too little for segments of {} bytes; {LARGER}, or \
                 pack with a smaller --seg-shift",
                1u64 << self.info.seg_shift
            ),
            Err(e) => Err(e.into()),
        }
    }

    pub fn source(&self) -> Result<FileSource> {
        Ok(FileSource {
            meta: fs::read(self.dir.join("meta.bin"))?,
            body: File::open(self.dir.join("body.bin"))?,
            seg_shift: self.info.seg_shift,
            body_len: self.info.body_len,
        })
    }

    /// Notes in the spool that the `send` now running removes it when it
    /// ends (see [`Spool::abandoned`]).
    pub fn mark_not_kept(&self) {
        let _ = fs::write(self.dir.join(NOT_KEPT), std::process::id().to_string());
    }

    /// Whether this spool was not to be kept, and the `send` that would have
    /// removed it is gone: it was killed before it could.
    pub fn abandoned(&self) -> bool {
        fs::read_to_string(self.dir.join(NOT_KEPT)).is_ok_and(|pid| process_gone(pid.trim()))
    }

    pub fn disk_size(&self) -> u64 {
        self.info.body_len + self.info.meta_len as u64
    }

    pub fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(self.dir)
    }
}

/// Whether the process with this id is no longer there. (Only where that
/// can be told: elsewhere, and of an id that cannot be read, the answer is
/// no — what is spared wrongly goes after two weeks like every spool.)
fn process_gone(pid: &str) -> bool {
    #[cfg(unix)]
    {
        match pid.parse::<libc::pid_t>() {
            // (Signal 0 sends nothing: it only says whether one could be sent.)
            Ok(pid) if pid > 0 => {
                let refused = unsafe { libc::kill(pid, 0) } != 0;
                refused && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Removes spools older than two weeks, and those a `send --no-keep` that
/// was killed left behind (best effort).
fn cleanup_old(root: &std::path::Path) {
    let now = util::now();
    for spool in Spool::list() {
        if now - spool.info.created > MAX_AGE_SECS || spool.abandoned() {
            let _ = spool.remove();
        }
    }
    remove_stale_tmp(root, now);
}

/// Removes leftovers of interrupted spool creation. Not what was written to
/// within the last day: that may be another `send` still packing (a large
/// one takes long, and removing its directory from under it made it fail
/// at the very end).
fn remove_stale_tmp(root: &std::path::Path, now: i64) {
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(".tmp-") && !packing(&e.path(), now) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// Whether this is a spool in the making that may still be packed by a
/// `send` that is running (written to within the last day): nothing may
/// remove it (`qrsend storage clean` neither).
pub fn packing(path: &std::path::Path, now: i64) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with(".tmp-"))
        && now - util::disk_use(path).1 <= STALE_TMP_SECS
}

pub struct FileSource {
    meta: Vec<u8>,
    body: File,
    seg_shift: u8,
    body_len: u64,
}

impl SegmentSource for FileSource {
    fn segment(&mut self, index: u32) -> io::Result<Vec<u8>> {
        if index == 0 {
            return Ok(self.meta.clone());
        }
        let nominal = 1u64 << self.seg_shift;
        let start = (index as u64 - 1) * nominal;
        let len = self.body_len.saturating_sub(start).min(nominal) as usize;
        let mut buf = vec![0u8; len];
        self.body.seek(SeekFrom::Start(start))?;
        self.body.read_exact(&mut buf)?;
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spool_another_send_is_packing_is_left_alone() {
        let root = std::env::temp_dir().join(format!("qrsend-spool-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (fresh, stale) = (root.join(".tmp-0000aaaa"), root.join(".tmp-0000bbbb"));
        for dir in [&fresh, &stale] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("body.bin"), b"being packed").unwrap();
        }
        // The second one was last written to two days ago.
        let now = util::now();
        let then = util::unix_time(now - 2 * 24 * 3600).unwrap();
        for path in [stale.join("body.bin"), stale.clone()] {
            // (`std::fs::set_times` needs Rust 1.99; a directory on Windows
            // opens only with backup semantics and attribute access.)
            let mut options = fs::OpenOptions::new();
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
                const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
                options
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            }
            #[cfg(not(windows))]
            options.read(true);
            let file = options.open(&path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(then))
                .unwrap();
        }
        remove_stale_tmp(&root, now);
        assert!(fresh.join("body.bin").exists());
        assert!(!stale.exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
