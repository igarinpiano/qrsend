//! Turning a completed inbox session into files (or text).

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use qrsend_core::crypto::{self, DeviceIdentity};
use qrsend_core::frame::FLAG_ENCRYPTED;
use qrsend_core::manifest::{Entry, EntryType, Kind, Manifest, session_hex};
use qrsend_core::payload::{UnpackSink, unpack, unpack_text};
use qrsend_core::sanitize::{SafePath, numbered_name};

use crate::store::Store;
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Conflict {
    /// Keep both: save as "name (1).ext"
    Rename,
    /// Replace existing files (directories are merged)
    Overwrite,
    /// Keep the existing file and drop the received one
    Skip,
}

pub struct ExtractOptions {
    pub out: PathBuf,
    pub conflict: Conflict,
    pub stdout: bool,
    pub copy: bool,
}

pub enum Outcome {
    Text(String),
    Files {
        saved: Vec<PathBuf>,
        skipped: Vec<PathBuf>,
    },
    Stdout,
}

/// Checks the stored body against the manifest's BLAKE3.
pub fn verify_body(store: &Store, manifest: &Manifest) -> Result<()> {
    let mut f = File::open(store.body_path())?;
    let len = f.metadata()?.len();
    if len < manifest.body.length {
        bail!("stored body is incomplete");
    }
    let mut hasher = blake3::Hasher::new();
    io::copy(&mut (&mut f).take(manifest.body.length), &mut hasher)?;
    if hasher.finalize().to_hex().as_str() != manifest.body.blake3 {
        bail!("received data does not match the sender's checksum");
    }
    Ok(())
}

/// The stored body, decrypted when the session is encrypted.
fn body_reader(
    store: &Store,
    manifest: &Manifest,
    me: Option<&DeviceIdentity>,
) -> Result<Box<dyn Read>> {
    let f = File::open(store.body_path())?;
    let raw = BufReader::with_capacity(1 << 20, f.take(manifest.body.length));
    if store.params().flags & FLAG_ENCRYPTED == 0 {
        return Ok(Box::new(raw));
    }
    let me = me.context("this transfer is encrypted, but this device has no identity")?;
    Ok(Box::new(crypto::decrypt_reader(raw, me.as_age())?))
}

struct FsSink {
    root: PathBuf,
}

impl UnpackSink for FsSink {
    fn dir(&mut self, path: &SafePath, _: &Entry) -> io::Result<()> {
        fs::create_dir_all(path.join_to(&self.root))
    }

    fn file(&mut self, path: &SafePath, entry: &Entry, content: &mut dyn Read) -> io::Result<()> {
        let mut target = path.join_to(&self.root);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        // Made anew, never written over: two names of the transfer may be
        // one name to this file system (it may fold case or accents in ways
        // the planning of the paths does not know), and the second would
        // silently replace the first. It gets a number instead.
        let create = |at: &Path| fs::OpenOptions::new().write(true).create_new(true).open(at);
        let mut n = 0;
        let file = loop {
            match create(&target) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 10_000 => {
                    n += 1;
                    target.set_file_name(numbered_name(path.file_name(), n));
                }
                opened => break opened?,
            }
        };
        let mut w = BufWriter::with_capacity(1 << 20, file);
        io::copy(content, &mut w)?;
        let file = w.into_inner().map_err(|e| e.into_error())?;
        apply_metadata(&file, entry);
        Ok(())
    }
}

fn apply_metadata(file: &File, entry: &Entry) {
    #[cfg(unix)]
    if let Some(mode) = entry.mode {
        use std::os::unix::fs::PermissionsExt;
        // Only the executable bit is honored.
        let perm = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
        let _ = file.set_permissions(fs::Permissions::from_mode(perm));
    }
    if let Some(time) = entry.mtime.and_then(util::unix_time) {
        let _ = file.set_times(fs::FileTimes::new().set_modified(time));
    }
}

struct StdoutSink;

impl UnpackSink for StdoutSink {
    fn dir(&mut self, _: &SafePath, _: &Entry) -> io::Result<()> {
        Ok(())
    }
    fn file(&mut self, _: &SafePath, _: &Entry, content: &mut dyn Read) -> io::Result<()> {
        let mut out = io::stdout().lock();
        io::copy(content, &mut out)?;
        out.flush()
    }
}

/// `dir/name`, or `dir/name (n)` when that already exists.
pub fn free_path(dir: &Path, name: &str) -> PathBuf {
    let plain = dir.join(name);
    if fs::symlink_metadata(&plain).is_err() {
        plain
    } else {
        free_name(dir, name)
    }
}

fn free_name(dir: &Path, name: &str) -> PathBuf {
    (1..)
        .map(|n| dir.join(numbered_name(name, n)))
        .find(|p| !p.exists() && fs::symlink_metadata(p).is_err())
        .unwrap()
}

/// Moves `src` to `dst` honoring the conflict policy.
fn place(
    src: &Path,
    dst: &Path,
    conflict: Conflict,
    saved: &mut Vec<PathBuf>,
    skipped: &mut Vec<PathBuf>,
) -> Result<()> {
    let exists = fs::symlink_metadata(dst).is_ok();
    if !exists {
        fs::rename(src, dst)?;
        saved.push(dst.to_path_buf());
        return Ok(());
    }
    match conflict {
        Conflict::Skip => skipped.push(dst.to_path_buf()),
        Conflict::Rename => {
            let name = dst.file_name().unwrap().to_string_lossy().into_owned();
            let target = free_name(dst.parent().unwrap(), &name);
            fs::rename(src, &target)?;
            saved.push(target);
        }
        Conflict::Overwrite => {
            let dst_meta = fs::symlink_metadata(dst)?;
            if src.is_dir() && dst_meta.is_dir() {
                for child in fs::read_dir(src)? {
                    let child = child?;
                    place(
                        &child.path(),
                        &dst.join(child.file_name()),
                        conflict,
                        saved,
                        skipped,
                    )?;
                }
                return Ok(());
            }
            if dst_meta.is_dir() {
                fs::remove_dir_all(dst)?;
            } else {
                fs::remove_file(dst)?;
            }
            fs::rename(src, dst)?;
            saved.push(dst.to_path_buf());
        }
    }
    Ok(())
}

pub fn finalize(
    store: &Store,
    manifest: &Manifest,
    me: Option<&DeviceIdentity>,
    opts: &ExtractOptions,
) -> Result<Outcome> {
    verify_body(store, manifest)?;
    let reader = body_reader(store, manifest, me)?;
    match manifest.kind {
        Kind::Text => {
            let text = unpack_text(manifest, reader)?;
            if opts.copy {
                copy_to_clipboard(&text)?;
            }
            Ok(Outcome::Text(text))
        }
        Kind::Files if opts.stdout => {
            let files = manifest
                .entries
                .iter()
                .filter(|e| e.kind == EntryType::File)
                .count();
            if files != 1 {
                bail!("--stdout needs a transfer with exactly one file (this one has {files})");
            }
            unpack(manifest, reader, &mut StdoutSink)?;
            Ok(Outcome::Stdout)
        }
        Kind::Files => {
            fs::create_dir_all(&opts.out)
                .with_context(|| format!("cannot create {}", opts.out.display()))?;
            let partial = opts.out.join(format!(
                ".qrsend-{}.partial",
                session_hex(store.state.session_id)
            ));
            if let Ok(meta) = fs::symlink_metadata(&partial) {
                // A stray file or link at this path must not wedge export.
                if meta.is_dir() {
                    fs::remove_dir_all(&partial)?;
                } else {
                    fs::remove_file(&partial)?;
                }
            }
            // Made anew (never one that someone else put there), and for this
            // user only while it fills.
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&partial)?;
            }
            #[cfg(not(unix))]
            fs::DirBuilder::new().create(&partial)?;
            if let Err(e) = unpack(
                manifest,
                reader,
                &mut FsSink {
                    root: partial.clone(),
                },
            ) {
                let _ = fs::remove_dir_all(&partial);
                return Err(e.into());
            }
            let (mut saved, mut skipped) = (Vec::new(), Vec::new());
            let mut tops: Vec<_> = fs::read_dir(&partial)?.collect::<Result<_, _>>()?;
            tops.sort_by_key(|e| e.file_name());
            for top in tops {
                place(
                    &top.path(),
                    &opts.out.join(top.file_name()),
                    opts.conflict,
                    &mut saved,
                    &mut skipped,
                )?;
            }
            fs::remove_dir_all(&partial)?;
            Ok(Outcome::Files { saved, skipped })
        }
    }
}

pub fn copy_to_clipboard(text: &str) -> Result<()> {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (cmd, args) in candidates {
        let Ok(mut child) = Command::new(cmd).args(*args).stdin(Stdio::piped()).spawn() else {
            continue;
        };
        // A tool that exits early (e.g. wl-copy without Wayland) fails the
        // write; fall through to the next candidate instead of giving up.
        let wrote = child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .is_ok();
        if wrote && child.wait()?.success() {
            return Ok(());
        }
    }
    bail!("no clipboard tool found (install wl-copy, xclip or xsel)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_is_taken_is_never_written_over() {
        // Two names of a transfer that are one name to the file system
        // (here: the same name twice, which is what folding makes of them).
        let root = std::env::temp_dir().join(format!("qrsend-extract-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut sink = FsSink { root: root.clone() };
        let path = SafePath::parse("dir/name.txt").unwrap();
        let entry = Entry {
            path: "dir/name.txt".into(),
            kind: EntryType::File,
            size: Some(5),
            blake3: None,
            mode: None,
            mtime: None,
        };
        sink.file(&path, &entry, &mut &b"first"[..]).unwrap();
        sink.file(&path, &entry, &mut &b"other"[..]).unwrap();
        assert_eq!(fs::read(root.join("dir/name.txt")).unwrap(), b"first");
        assert_eq!(fs::read(root.join("dir/name (1).txt")).unwrap(), b"other");
        fs::remove_dir_all(&root).unwrap();
    }
}
