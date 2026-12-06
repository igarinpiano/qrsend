//! WebAssembly bindings used by the QRSend web app.
//!
//! The app runs these in a Web Worker. Nothing large is kept in WebAssembly
//! memory: packed bodies are written out through a JavaScript callback as
//! they are produced, segments are read back through another callback when
//! frames are generated, received segments are handed to JavaScript to store,
//! and extraction streams from storage to storage. JavaScript backs those
//! callbacks with OPFS files (synchronous access handles).
//!
//! Private keys can stay outside too: with WebCrypto the app holds
//! non-extractable keys, computes X25519 shared secrets and Ed25519
//! signatures itself, and passes only those results in. [`Identity`] is the
//! fallback for browsers without those WebCrypto algorithms (and the source
//! for migrating identities created by earlier versions).

use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};

use js_sys::{Array, Function, Object, Reflect, Uint8Array};
use qrsend_core::crypto::{
    self, DeviceIdentity, DevicePublic, IdRead, IdReader, OneTimeKey, OneTimeRead, OneTimeReader,
    OpenMetaError, SharedSecrets, Signed,
};
use qrsend_core::direct::{self, DirectSender, Record};
use qrsend_core::fec;
use qrsend_core::feedback::{self, Feedback, SenderNotice};
use qrsend_core::frame::{self, FLAG_ENCRYPTED, Frame, META_INDEX};
use qrsend_core::link::{self, LinkPart};
use qrsend_core::manifest::{
    Body, Entry, EntryType, Kind, MANIFEST_VERSION, Manifest, MetaEnvelope, MetaSignature,
    content_session_id, session_hex, signed_message,
};
use qrsend_core::payload::{
    BodyDigest, BodyHasher, PackOptions, Packed, Packer, UnpackSink, segment_hash,
};
use qrsend_core::pq::{self, Level, OnceSecret, PqPublic, PqSecret};
use qrsend_core::qr::{self, Ec, QrParams};
use qrsend_core::receiver::{Event, Receiver, SessionParams};
use qrsend_core::resume::ResumeCode;
use qrsend_core::sanitize::SafePath;
use qrsend_core::schedule::{Recurring, ScheduleConfig};
use qrsend_core::sender::{SegmentSource, Sender, SessionLayout};
use qrsend_core::sound;
use qrsend_core::tune;
use serde::Serialize;
use wasm_bindgen::prelude::*;

type JsResult<T> = Result<T, JsError>;

const SEG_SHIFT: u8 = 20;

fn js_err(e: impl std::fmt::Display) -> JsError {
    JsError::new(&e.to_string())
}

fn to_js<T: Serialize>(v: &T) -> JsResult<JsValue> {
    v.serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(js_err)
}

fn io_err(e: JsValue) -> io::Error {
    io::Error::other(
        e.as_string()
            .or_else(|| js_sys::Error::from(e).message().as_string())
            .unwrap_or_default(),
    )
}

fn key32(bytes: &[u8], what: &str) -> JsResult<[u8; 32]> {
    bytes
        .try_into()
        .map_err(|_| js_err(format!("{what} must be 32 bytes")))
}

fn set(obj: &Object, key: &str, value: impl Into<JsValue>) {
    let _ = Reflect::set(obj, &key.into(), &value.into());
}

#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

fn qr_params(version: u8, ec: &str) -> JsResult<QrParams> {
    if !(1..=40).contains(&version) {
        return Err(js_err("QR version must be 1..=40"));
    }
    Ok(QrParams {
        version,
        ec: ec.parse::<Ec>().map_err(js_err)?,
    })
}

/// Bytes of payload per QR code for this version / error correction level.
#[wasm_bindgen(js_name = symbolSize)]
pub fn symbol_size(version: u8, ec: &str) -> JsResult<usize> {
    Ok(qr_params(version, ec)?.symbol_size())
}

#[derive(Serialize)]
struct ParamsInfo {
    version: u8,
    ec: String,
    modules: usize,
    #[serde(rename = "symbolSize")]
    symbol_size: usize,
}

fn params_info(p: QrParams) -> ParamsInfo {
    ParamsInfo {
        version: p.version,
        ec: format!("{:?}", p.ec),
        modules: p.modules(),
        symbol_size: p.symbol_size(),
    }
}

/// The code size chosen for a transfer of this size: `{ version, ec, modules, symbolSize }`.
#[wasm_bindgen(js_name = autoParams)]
pub fn auto_params(meta_len: u32, body_len: f64) -> JsResult<JsValue> {
    to_js(&params_info(qr::auto_params(meta_len, body_len as u64)))
}

/// Gap between codes in a grid, in modules.
#[wasm_bindgen(js_name = quietModules)]
pub fn quiet_modules() -> usize {
    qr::QUIET
}

/// A rendered QR code: `width × width` modules, 1 = dark.
#[wasm_bindgen]
pub struct QrImage {
    width: usize,
    modules: Vec<u8>,
}

#[wasm_bindgen]
impl QrImage {
    #[wasm_bindgen(getter)]
    pub fn width(&self) -> usize {
        self.width
    }

    #[wasm_bindgen(getter)]
    pub fn modules(&self) -> Uint8Array {
        Uint8Array::from(&self.modules[..])
    }
}

/// Renders arbitrary text (device IDs).
#[wasm_bindgen(js_name = renderText)]
pub fn render_text(text: &str) -> JsResult<QrImage> {
    let m = qr::render_text(text).map_err(js_err)?;
    Ok(QrImage {
        width: m.width,
        modules: m.modules.into_iter().map(u8::from).collect(),
    })
}

/// Decodes QR codes in an RGBA image (fallback when no other detector exists).
#[wasm_bindgen(js_name = detectRgba)]
pub fn detect_rgba(width: usize, height: usize, rgba: &[u8]) -> Array {
    let luma: Vec<u8> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[r, g, b, _]| ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8)
        .collect();
    qr::detect(qr::Luma {
        width,
        height,
        pixels: &luma,
    })
    .into_iter()
    .map(JsValue::from)
    .collect()
}

// ---------------------------------------------------------------- identity

#[derive(Serialize)]
struct DeviceInfo {
    name: String,
    fingerprint: String,
    id: String,
    /// Whether the ID holds post-quantum keys.
    pq: bool,
    /// Whether those are the strongest ones (ML-KEM-1024, ML-DSA-87 and
    /// SLH-DSA); false with the earlier ones (ML-KEM-768, ML-DSA-65: an ID
    /// from 0.1.11 to 0.1.18) or none.
    strongest: bool,
    /// The fingerprint of the device's older keys alone: the same for the
    /// ID a device had before post-quantum keys and the one it has with
    /// them, which is how the two are known to be one device.
    classic: String,
}

fn device_info(p: &DevicePublic) -> DeviceInfo {
    DeviceInfo {
        name: p.name.clone(),
        fingerprint: p.fingerprint(),
        id: p.to_id_string(),
        pq: p.pq.is_some(),
        strongest: p.level() == Some(Level::Strongest),
        classic: p.classic().fingerprint(),
    }
}

/// The ID a device had before post-quantum keys (the one versions before
/// them read), of the device with this ID: `{ name, fingerprint, id, … }`.
#[wasm_bindgen(js_name = classicDeviceId)]
pub fn classic_device_id(id: &str) -> JsResult<JsValue> {
    to_js(&device_info(
        &DevicePublic::parse(id).map_err(js_err)?.classic(),
    ))
}

/// Parses a `qrsend-id:…` string: `{ name, fingerprint, id }`.
#[wasm_bindgen(js_name = parseDeviceId)]
pub fn parse_device_id(id: &str) -> JsResult<JsValue> {
    to_js(&device_info(&DevicePublic::parse(id).map_err(js_err)?))
}

/// The colors of a color code worth showing (bit 0 red, 1 green, 2 blue) to
/// a camera that reports `seen`, out of those `shown`.
#[wasm_bindgen(js_name = colorsWorthShowing)]
pub fn colors_worth_showing(shown: u8, seen: u8) -> u8 {
    feedback::colors_worth_showing(shown, seen)
}

/// SHA-256 fingerprint of the DTLS certificate that follows from `seed`: the
/// one a receiver that cannot show an answer connects with (see
/// `qrsend_core::linkcert`).
#[wasm_bindgen(js_name = linkCertificateFingerprint)]
pub fn link_certificate_fingerprint(seed: &[u8]) -> Vec<u8> {
    qrsend_core::linkcert::certificate(seed)
        .fingerprint()
        .to_vec()
}

/// Whether two device IDs are of one device: the same keys, whatever the
/// names in them. `classic`: going by the keys from before post-quantum
/// ones alone, which a device keeps when it is given the others (its older
/// ID and its current one are then the same device).
///
/// The keys themselves are compared, not their fingerprints: a fingerprint
/// is short enough for a person to compare, and so short enough for
/// someone to make keys that share it.
#[wasm_bindgen(js_name = sameDevice)]
pub fn same_device(a: &str, b: &str, classic: bool) -> bool {
    let (Ok(a), Ok(b)) = (DevicePublic::parse(a), DevicePublic::parse(b)) else {
        return false;
    };
    match classic {
        true => a.classic() == b.classic(),
        false => a == b,
    }
}

/// Whether `signature` is the Ed25519 signature of the device with this ID
/// over `message`.
#[wasm_bindgen(js_name = verifyDeviceSignature)]
pub fn verify_device_signature(device_id: &str, message: &[u8], signature: &[u8]) -> bool {
    DevicePublic::parse(device_id).is_ok_and(|d| d.verify_bytes(message, signature))
}

/// `{ name, fingerprint, id }` of a device given its raw public keys
/// (identities whose private keys live in WebCrypto). `pq_public`: its
/// post-quantum public keys, if it has them (see [`pq_generate`]).
#[wasm_bindgen(js_name = deviceInfo)]
pub fn device_info_from_keys(
    name: &str,
    x25519_public: &[u8],
    ed25519_public: &[u8],
    pq_public: Option<Vec<u8>>,
) -> JsResult<JsValue> {
    let mut p = DevicePublic::from_raw(
        name,
        &key32(x25519_public, "X25519 key")?,
        &key32(ed25519_public, "Ed25519 key")?,
    )
    .map_err(js_err)?;
    if let Some(bytes) = pq_public {
        p.pq = Some(PqPublic::from_bytes(&bytes).ok_or_else(|| js_err("bad post-quantum keys"))?);
    }
    to_js(&device_info(&p))
}

// The post-quantum keys of a device (PROTOCOL §9.1). WebCrypto has no such
// keys, so they are held as the seeds they grow from: 64 bytes for ML-KEM,
// then 32 for ML-DSA, then (the strongest keys) 96 for SLH-DSA. Every
// decryption and every signature takes the device's X25519 or Ed25519 key as
// well, which stays where it is.

fn pq_secret(seeds: &[u8]) -> JsResult<PqSecret> {
    const EARLIER: usize = pq::KEM_SEED + pq::SIG_SEED;
    let slh_seed = match seeds.len() {
        EARLIER => None,
        n if n == EARLIER + pq::SLH_SEED => Some(seeds[EARLIER..].try_into().unwrap()),
        _ => return Err(js_err("bad post-quantum keys")),
    };
    let (kem, sig) = seeds[..EARLIER].split_at(pq::KEM_SEED);
    Ok(PqSecret {
        kem_seed: kem.try_into().unwrap(),
        sig_seed: sig.try_into().unwrap(),
        slh_seed,
    })
}

fn pq_seeds(secret: &PqSecret) -> Vec<u8> {
    let mut seeds = [&secret.kem_seed[..], &secret.sig_seed[..]].concat();
    if let Some(slh) = &secret.slh_seed {
        seeds.extend_from_slice(slh);
    }
    seeds
}

fn pq_keys(secret: &PqSecret) -> Object {
    let o = Object::new();
    set(&o, "seeds", Uint8Array::from(&pq_seeds(secret)[..]));
    set(
        &o,
        "public",
        Uint8Array::from(&secret.public().to_bytes()[..]),
    );
    o
}

/// New post-quantum keys, the strongest: `{ seeds, public }` (the secret,
/// and what goes into the device ID).
#[wasm_bindgen(js_name = pqGenerate)]
pub fn pq_generate() -> JsResult<Object> {
    Ok(pq_keys(&PqSecret::generate().map_err(js_err)?))
}

/// Gives post-quantum keys of the earlier kind (ML-KEM-768, ML-DSA-65 alone)
/// the strongest ones as well: `{ seeds, public }`, or undefined if they had
/// them. The earlier keys stay (they grow from the same seeds).
#[wasm_bindgen(js_name = pqStrengthen)]
pub fn pq_strengthen(seeds: &[u8]) -> JsResult<Option<Object>> {
    let mut secret = pq_secret(seeds)?;
    Ok(match secret.strengthen().map_err(js_err)? {
        true => Some(pq_keys(&secret)),
        false => None,
    })
}

/// The earlier post-quantum public keys (ML-KEM-768, ML-DSA-65) of these
/// seeds: what goes into the ID that versions 0.1.11 to 0.1.18 read.
#[wasm_bindgen(js_name = pqEarlierPublic)]
pub fn pq_earlier_public(seeds: &[u8]) -> JsResult<Vec<u8>> {
    Ok(pq_secret(seeds)?.earlier_public().to_bytes())
}

/// The post-quantum signatures over the message returned by
/// [`SendJob::seal`]: ML-DSA-65, and with the strongest keys ML-DSA-87 and
/// SLH-DSA as well (the latter takes about a second or more here).
#[wasm_bindgen(js_name = pqSign)]
pub fn pq_sign(seeds: &[u8], message: &[u8]) -> JsResult<Vec<u8>> {
    Ok(pq_secret(seeds)?.sign(message))
}

// One-time keys (forward secrecy, PROTOCOL §9.2): the receiver shows one
// before a transfer, the sender encrypts to it as well, and the receiver
// destroys its secret half once the transfer has arrived.

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new one-time key of the device with these public keys: `{ secret, id,
/// text, codes }` (the secret half to keep until the transfer has arrived;
/// its name; what the sender is shown, as a line of text and as codes).
#[wasm_bindgen(js_name = oneTimeGenerate)]
pub fn one_time_generate(x25519_public: &[u8], ed25519_public: &[u8]) -> JsResult<Object> {
    let owner = DevicePublic::from_raw(
        "",
        &key32(x25519_public, "X25519 key")?,
        &key32(ed25519_public, "Ed25519 key")?,
    )
    .map_err(js_err)?
    .once_owner();
    let secret = OnceSecret::generate().map_err(js_err)?;
    let key = OneTimeKey {
        owner,
        public: secret.public(),
    };
    let codes: Array = key
        .codes(ID_CODES.capacity_chars())
        .map_err(js_err)?
        .iter()
        .map(|c| JsValue::from_str(c))
        .collect();
    let o = Object::new();
    set(&o, "secret", Uint8Array::from(&secret.to_bytes()[..]));
    set(&o, "id", JsValue::from_str(&hex(&key.public.id())));
    set(&o, "text", JsValue::from_str(&key.to_text()));
    set(&o, "codes", codes);
    Ok(o)
}

/// The name (see `oneTimeGenerate`) of the one-time key with this secret half.
#[wasm_bindgen(js_name = oneTimeId)]
pub fn one_time_id(secret: &[u8]) -> JsResult<String> {
    let secret = OnceSecret::from_bytes(secret).ok_or_else(|| js_err("bad one-time key"))?;
    Ok(hex(&secret.public().id()))
}

/// The names of the one-time keys an encrypted file (its start is enough)
/// was made for: what the receiver destroys once the transfer has arrived.
#[wasm_bindgen(js_name = oneTimeUsed)]
pub fn one_time_used(age_bytes: &[u8]) -> Array {
    crypto::once_used(age_bytes)
        .iter()
        .map(|id| JsValue::from_str(&hex(id)))
        .collect()
}

/// Whether this one-time key (as text) is that of the device with this ID.
#[wasm_bindgen(js_name = oneTimeBelongs)]
pub fn one_time_belongs(key: &str, device_id: &str) -> bool {
    match (OneTimeKey::from_text(key), DevicePublic::parse(device_id)) {
        (Ok(key), Ok(device)) => device.with_once(&key).is_ok(),
        _ => false,
    }
}

/// Puts a one-time key together from the codes a camera reads (or takes it
/// as text).
#[wasm_bindgen]
#[derive(Default)]
pub struct OneTimeCollector {
    reader: OneTimeReader,
}

#[derive(Serialize)]
struct OneTimeProgress {
    /// The key as text, once all of it is here.
    key: Option<String>,
    have: usize,
    of: usize,
}

#[wasm_bindgen]
impl OneTimeCollector {
    #[wasm_bindgen(constructor)]
    pub fn new() -> OneTimeCollector {
        OneTimeCollector::default()
    }

    /// Takes a code: `{ key, have, of }`.
    pub fn add(&mut self, text: &str) -> JsResult<JsValue> {
        let (key, have, of) = match self.reader.add(text) {
            OneTimeRead::Whole(key) => (Some(key.to_text()), 1, 1),
            OneTimeRead::Part { have, of } => (None, have, of),
            OneTimeRead::Other => (None, 0, 0),
        };
        to_js(&OneTimeProgress { key, have, of })
    }
}

/// The codes a device ID is shown as: one for an ID of the older kind,
/// several for one with post-quantum keys (in any order, as often as it
/// takes).
#[wasm_bindgen(js_name = deviceIdCodes)]
pub fn device_id_codes(id: &str) -> JsResult<Array> {
    let codes = DevicePublic::parse(id)
        .map_err(js_err)?
        .id_codes(ID_CODES.capacity_chars())
        .map_err(js_err)?;
    Ok(codes.iter().map(|c| JsValue::from_str(c)).collect())
}

/// The size of the codes of an ID with post-quantum keys (as the command
/// line shows them: about nine).
const ID_CODES: QrParams = QrParams {
    version: 15,
    ec: Ec::M,
};

/// Puts a device ID together from the codes a camera reads.
#[wasm_bindgen]
#[derive(Default)]
pub struct IdCollector {
    reader: IdReader,
}

#[derive(Serialize)]
struct IdProgress {
    /// The ID, once all of it is here.
    device: Option<DeviceInfo>,
    /// Parts read so far, and how many there are (0: this was no ID code).
    have: usize,
    of: usize,
}

#[wasm_bindgen]
impl IdCollector {
    #[wasm_bindgen(constructor)]
    pub fn new() -> IdCollector {
        IdCollector::default()
    }

    /// Takes a code: `{ device, have, of }`.
    pub fn add(&mut self, text: &str) -> JsResult<JsValue> {
        let (device, have, of) = match self.reader.add(text) {
            IdRead::Whole(device) => (Some(device_info(&device)), 1, 1),
            IdRead::Part { have, of } => (None, have, of),
            IdRead::Other => (None, 0, 0),
        };
        to_js(&IdProgress { device, have, of })
    }
}

/// Ephemeral public keys of the X25519 stanzas of an age file (its header is
/// enough). One shared secret per key is needed to decrypt it.
#[wasm_bindgen(js_name = stanzaKeys)]
pub fn stanza_keys(age_bytes: &[u8]) -> JsResult<Array> {
    Ok(crypto::x25519_stanza_keys(age_bytes)
        .map_err(js_err)?
        .iter()
        .map(|k| JsValue::from(Uint8Array::from(&k[..])))
        .collect())
}

/// A device identity whose private keys are held in WebAssembly memory.
/// Only for browsers without WebCrypto X25519 / Ed25519, and for migrating
/// identities stored by earlier versions.
#[wasm_bindgen]
pub struct Identity {
    inner: DeviceIdentity,
}

#[wasm_bindgen]
impl Identity {
    pub fn generate(name: &str) -> JsResult<Identity> {
        Ok(Identity {
            inner: DeviceIdentity::generate(name).map_err(js_err)?,
        })
    }

    pub fn parse(secret: &str) -> JsResult<Identity> {
        Ok(Identity {
            inner: DeviceIdentity::parse(secret).map_err(js_err)?,
        })
    }

    /// Secret key material (store privately).
    pub fn secret(&self) -> String {
        self.inner.to_secret_string()
    }

    pub fn rename(&mut self, name: &str) {
        self.inner.name = name.to_string();
    }

    /// `{ name, fingerprint, id }`
    pub fn info(&self) -> JsResult<JsValue> {
        to_js(&device_info(&self.inner.public()))
    }

    /// Gives an identity from before post-quantum keys, or with the earlier
    /// ones, the strongest (the others stay). False: it had them.
    pub fn upgrade(&mut self) -> JsResult<bool> {
        self.inner.upgrade().map_err(js_err)
    }

    /// `{ name, fingerprint, id, … }` of this device as versions 0.1.11 to
    /// 0.1.18 know it (the earlier post-quantum keys); undefined without them.
    #[wasm_bindgen(js_name = earlierInfo)]
    pub fn earlier_info(&self) -> JsResult<JsValue> {
        match self.inner.earlier_public() {
            Some(p) => to_js(&device_info(&p)),
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// `{ x25519Secret, x25519Public, ed25519Seed, ed25519Public }` as byte
    /// arrays, for importing into WebCrypto; and `pqSeeds` / `pqPublic` if
    /// the identity has post-quantum keys.
    #[wasm_bindgen(js_name = rawKeys)]
    pub fn raw_keys(&self) -> Object {
        let raw = self.inner.raw_keys();
        let o = Object::new();
        set(&o, "x25519Secret", Uint8Array::from(&raw.x25519_secret[..]));
        set(&o, "x25519Public", Uint8Array::from(&raw.x25519_public[..]));
        set(&o, "ed25519Seed", Uint8Array::from(&raw.ed25519_seed[..]));
        set(
            &o,
            "ed25519Public",
            Uint8Array::from(&raw.ed25519_public[..]),
        );
        if let Some(secret) = &raw.pq {
            set(&o, "pqSeeds", Uint8Array::from(&pq_seeds(secret)[..]));
            set(
                &o,
                "pqPublic",
                Uint8Array::from(&secret.public().to_bytes()[..]),
            );
        }
        o
    }

    /// Signs the message returned by [`SendJob::seal`].
    pub fn sign(&self, message: &[u8]) -> Uint8Array {
        Uint8Array::from(&self.inner.sign_bytes(message)[..])
    }

    /// The ML-DSA signature over the same message, by an identity with
    /// post-quantum keys.
    #[wasm_bindgen(js_name = signPq)]
    pub fn sign_pq(&self, message: &[u8]) -> Option<Vec<u8>> {
        self.inner.raw_keys().pq.map(|secret| secret.sign(message))
    }
}

/// The key used to decrypt: held here (legacy) or represented by shared
/// secrets computed by WebCrypto.
enum Keys {
    None,
    Legacy(Box<DeviceIdentity>),
    Shared(Box<SharedSecrets>),
}

impl Keys {
    fn as_age(&self) -> Option<&dyn crypto::AgeIdentity> {
        match self {
            Keys::None => None,
            Keys::Legacy(id) => Some(id.as_age()),
            Keys::Shared(s) => Some(&**s),
        }
    }
}

// ---------------------------------------------------------------- sending

/// Writes body bytes to JavaScript (`write(Uint8Array)`), which appends them
/// to the spool file.
struct JsWriter(Function);

impl Write for JsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .call1(&JsValue::NULL, &Uint8Array::from(buf))
            .map_err(io_err)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Spool = BodyHasher<BufWriter<JsWriter>>;

enum BodySink {
    Plain(Spool),
    Encrypted(crypto::EncryptWriter<Spool>),
}

impl Write for BodySink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            BodySink::Plain(w) => w.write(buf),
            BodySink::Encrypted(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            BodySink::Plain(w) => w.flush(),
            BodySink::Encrypted(w) => w.flush(),
        }
    }
}

impl BodySink {
    fn finish(self) -> io::Result<BodyDigest> {
        let spool = match self {
            BodySink::Plain(w) => w,
            BodySink::Encrypted(w) => w.finish()?,
        };
        let (mut out, digest) = spool.finish()?;
        out.flush()?;
        Ok(digest)
    }
}

fn pack_options() -> PackOptions {
    PackOptions {
        zstd_level: Some(3),
        zstd_workers: 0,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SendInfo {
    session: String,
    flags: u8,
    seg_shift: u8,
    meta_len: u32,
    body_len: f64,
    summary: String,
    encrypted: bool,
    /// Of an encrypted transfer: "fs" (one-time keys of every receiver),
    /// "pq" (every receiver has post-quantum keys) or "older" (at least one
    /// is known by its older keys only).
    protection: Option<&'static str>,
    /// Some receiver is known by its earlier post-quantum keys (ML-KEM-768),
    /// or showed a one-time key of that size.
    earlier: bool,
}

/// Packs a transfer. Usage: configure recipients, add entries (file contents
/// in chunks) or a text, `seal()`, optionally sign, `finish()`.
#[wasm_bindgen]
pub struct SendJob {
    session_id: u32,
    write: Option<Function>,
    recipients: Vec<DevicePublic>,
    sender_name: Option<String>,
    packer: Option<Packer<BodySink>>,
    text: Option<String>,
    sealed: Option<(Manifest, MetaEnvelope)>,
    info: Option<SendInfo>,
}

#[wasm_bindgen]
impl SendJob {
    /// `write(Uint8Array)` receives the body bytes in order.
    #[wasm_bindgen(constructor)]
    pub fn new(write: Function) -> JsResult<SendJob> {
        let mut id = [0u8; 4];
        getrandom::getrandom(&mut id).map_err(js_err)?;
        Ok(SendJob {
            session_id: u32::from_le_bytes(id).max(1),
            write: Some(write),
            recipients: Vec::new(),
            sender_name: None,
            packer: None,
            text: None,
            sealed: None,
            info: None,
        })
    }

    /// Encrypt for this device ID. Call before adding content.
    /// `one_time_key`: the one-time key the device showed for this
    /// transfer (as text), to encrypt to as well (forward secrecy).
    #[wasm_bindgen(js_name = addRecipient)]
    pub fn add_recipient(&mut self, device_id: &str, one_time_key: Option<String>) -> JsResult<()> {
        if self.packer.is_some() {
            return Err(js_err("recipients must be added before content"));
        }
        let mut device = DevicePublic::parse(device_id).map_err(js_err)?;
        if let Some(key) = one_time_key {
            let key = OneTimeKey::from_text(&key).map_err(js_err)?;
            device = device.with_once(&key).map_err(js_err)?;
        }
        self.recipients.push(device);
        Ok(())
    }

    #[wasm_bindgen(js_name = setSenderName)]
    pub fn set_sender_name(&mut self, name: &str) {
        self.sender_name = Some(name.to_string());
    }

    fn sink(&mut self) -> JsResult<BodySink> {
        let write = self
            .write
            .take()
            .ok_or_else(|| js_err("job already sealed"))?;
        let spool = BodyHasher::new(
            BufWriter::with_capacity(1 << 20, JsWriter(write)),
            SEG_SHIFT,
        );
        Ok(if self.recipients.is_empty() {
            BodySink::Plain(spool)
        } else {
            BodySink::Encrypted(crypto::encrypt_writer(spool, &self.recipients).map_err(js_err)?)
        })
    }

    fn packer(&mut self) -> JsResult<&mut Packer<BodySink>> {
        if self.packer.is_none() {
            let sink = self.sink()?;
            self.packer = Some(Packer::new(sink, pack_options()).map_err(js_err)?);
        }
        Ok(self.packer.as_mut().unwrap())
    }

    #[wasm_bindgen(js_name = addDir)]
    pub fn add_dir(&mut self, path: &str) -> JsResult<()> {
        self.packer()?.add_dir(path, None);
        Ok(())
    }

    /// `mtime_ms` as `File.lastModified`.
    #[wasm_bindgen(js_name = beginFile)]
    pub fn begin_file(&mut self, path: &str, mtime_ms: Option<f64>) -> JsResult<()> {
        self.packer()?
            .begin_file(path, None, mtime_ms.map(|ms| (ms / 1000.0) as i64));
        Ok(())
    }

    #[wasm_bindgen(js_name = writeChunk)]
    pub fn write_chunk(&mut self, chunk: &[u8]) -> JsResult<()> {
        self.packer()?.write_chunk(chunk).map_err(js_err)
    }

    /// `size` is the size announced for the file; a mismatch is an error.
    #[wasm_bindgen(js_name = endFile)]
    pub fn end_file(&mut self, size: f64) -> JsResult<()> {
        self.packer()?.end_file(Some(size as u64)).map_err(js_err)?;
        Ok(())
    }

    /// Send a text instead of files.
    #[wasm_bindgen(js_name = setText)]
    pub fn set_text(&mut self, text: &str) {
        self.text = Some(text.to_string());
    }

    /// Finishes the body and builds the manifest. Returns the message a
    /// sender identity should sign (pass the signature to `finish`).
    pub fn seal(&mut self) -> JsResult<Uint8Array> {
        let (sink, packed): (BodySink, Packed) = match self.text.take() {
            Some(text) => {
                let sink = self.sink()?;
                Packer::text(sink, &text, pack_options()).map_err(js_err)?
            }
            None => {
                self.packer()?;
                self.packer.take().unwrap().finish().map_err(js_err)?
            }
        };
        let digest = sink.finish().map_err(js_err)?;
        // An unencrypted transfer gets a session id that follows from its
        // content, so that sending the same data again continues the same
        // session (see `content_session_id`). For that, nothing in the
        // manifest may depend on when it is made: its date is that of the
        // newest file. An encrypted transfer is other bytes every time.
        let repeatable = self.recipients.is_empty();
        let newest = packed.entries.iter().filter_map(|e| e.mtime).max();
        let mut manifest = Manifest {
            qrsend: MANIFEST_VERSION,
            session: session_hex(self.session_id),
            kind: packed.kind,
            created: match repeatable {
                true => newest.unwrap_or(0),
                false => (js_sys::Date::now() / 1000.0) as i64,
            },
            sender_name: self.sender_name.clone(),
            body: Body {
                length: digest.length,
                blake3: digest.blake3,
                segment_blake3: digest.segment_blake3,
                encoding: packed.encoding,
                plain_length: packed.plain_length,
            },
            entries: packed.entries,
        };
        if repeatable {
            self.session_id = content_session_id(&manifest);
            manifest.session = session_hex(self.session_id);
        }
        let envelope = MetaEnvelope::from_manifest(&manifest).map_err(js_err)?;
        let message = signed_message(self.session_id, &envelope.manifest_z);
        self.sealed = Some((manifest, envelope));
        Ok(Uint8Array::from(&message[..]))
    }

    /// Returns the meta segment. `signature` (64 bytes) and `signer` (the
    /// 32-byte Ed25519 public key) sign the manifest when given.
    pub fn finish(
        &mut self,
        signature: Option<Vec<u8>>,
        signer: Option<Vec<u8>>,
        pq_signature: Option<Vec<u8>>,
    ) -> JsResult<Uint8Array> {
        let (manifest, mut envelope) = self.sealed.take().ok_or_else(|| js_err("seal() first"))?;
        if let (Some(sig), Some(pk)) = (signature, signer) {
            if pq_signature
                .as_ref()
                .is_some_and(|s| s.len() != pq::SIGNATURE && s.len() != pq::SIGNATURES_STRONG)
            {
                return Err(js_err("bad post-quantum signature"));
            }
            envelope.signature = Some(MetaSignature {
                signer: key32(&pk, "signer key")?,
                signature: sig
                    .try_into()
                    .map_err(|_| js_err("signature must be 64 bytes"))?,
                pq: pq_signature,
            });
        }
        let mut meta = envelope.encode();
        let mut flags = 0;
        if !self.recipients.is_empty() {
            meta = crypto::encrypt(&meta, &self.recipients).map_err(js_err)?;
            flags |= FLAG_ENCRYPTED;
        }
        self.info = Some(SendInfo {
            session: session_hex(self.session_id),
            flags,
            seg_shift: SEG_SHIFT,
            meta_len: meta.len() as u32,
            body_len: manifest.body.length as f64,
            summary: summary(&manifest),
            encrypted: flags != 0,
            protection: (flags != 0).then(|| crypto::Protection::of(&self.recipients).word()),
            earlier: flags != 0 && crypto::Protection::earlier(&self.recipients),
        });
        Ok(Uint8Array::from(&meta[..]))
    }

    /// `{ session, flags, segShift, metaLen, bodyLen, summary, encrypted }` after `finish`.
    pub fn info(&self) -> JsResult<JsValue> {
        to_js(self.info.as_ref().ok_or_else(|| js_err("finish() first"))?)
    }
}

fn summary(m: &Manifest) -> String {
    match m.kind {
        Kind::Text => format!("Text ({} bytes)", m.body.plain_length),
        Kind::Files => {
            let tops: Vec<&str> = m
                .entries
                .iter()
                .filter(|e| !e.path.contains('/'))
                .map(|e| e.path.as_str())
                .collect();
            let files = m.file_count();
            let names = match tops.len() {
                0 => "(empty)".to_string(),
                1 => tops[0].to_string(),
                n => format!("{} and {} more", tops[0], n - 1),
            };
            format!(
                "{names} · {files} file{}",
                if files == 1 { "" } else { "s" }
            )
        }
    }
}

/// Reads segments from JavaScript (`read(index) -> Uint8Array`; 0 is meta).
#[derive(Clone)]
struct JsSource(Function);

impl SegmentSource for JsSource {
    fn segment(&mut self, index: u32) -> io::Result<Vec<u8>> {
        let value = self
            .0
            .call1(&JsValue::NULL, &index.into())
            .map_err(io_err)?;
        Ok(Uint8Array::new(&value).to_vec())
    }
}

/// An endless stream of QR codes for one packed transfer.
#[wasm_bindgen]
pub struct SendSession {
    sender: Sender<JsSource>,
    /// A second stream over the same data while a network connection is up:
    /// symbols too large for a QR code, each sent once (the connection loses
    /// nothing).
    direct: Option<DirectSender<JsSource>>,
    /// Records handed out for the connection since it came up.
    link_records: u64,
    /// Adjusts speed and density to what the receiver reports reading.
    tuner: Option<tune::Tuner>,
    config: ScheduleConfig,
    /// Whether it has been looked at yet if the receiver is continuing.
    receiver_seen: bool,
    source: JsSource,
    params: QrParams,
    frames: u64,
    /// Whether the stream tells the receiver that feedback codes are read.
    asking: bool,
    /// Whether the stream also says that feedback may come as sound.
    hearing: bool,
    /// The colors the codes are stacked in (0: black and white).
    colors: u8,
    /// Link codes (an offer to connect another way) to mix into the stream.
    link: Vec<String>,
    /// Codes shown since something besides data had to be said.
    since_extras: u64,
    /// When the offer to connect went out (milliseconds, as `Date.now`).
    offer_since: f64,
    /// When the next code besides data is due.
    extra_turn_due: Recurring,
    extra_turn: usize,
}

/// Symbol size of the stream for a network connection: a 1 MiB segment is
/// 256 symbols instead of thousands.
const WIDE_SYMBOL_SIZE: usize = 4096;

/// On a connection, every so many records one is a notice: a receiver that
/// has not read one off the screen yet learns there that feedback is wanted.
const LINK_NOTICE_EVERY: u64 = 256;

// A sender cannot see when a receiver starts reading. One that is ready from
// the first code gets everything said at the start; one that turns up half a
// minute later used to wait a long time for the file list and for the offer
// to connect (found on real devices). So while an offer waits to be taken,
// the stream turns to newcomers again and again: four seconds in every
// twelve, the offer and the file list come about twice and three times as
// often.
const GREETING_CYCLE_MS: f64 = 12_000.0;
const GREETING_MS: f64 = 4_000.0;

/// Whether the stream is turned to newcomers at the moment; `waiting_ms` is
/// how long the offer has been out.
fn greeting(waiting_ms: f64, offering: bool) -> bool {
    offering && waiting_ms.rem_euclid(GREETING_CYCLE_MS) < GREETING_MS
}

/// How often something besides data replaces a data code: often while a link
/// offer is waiting or the receiver has not answered yet (so it learns of it
/// at once), rarely otherwise.
fn extra_interval(shown: u64, offering: bool, answered: bool, greeting: bool) -> u64 {
    match (offering, answered, shown) {
        _ if greeting => 4,
        (true, ..) => 6,
        (false, true, _) => 64,
        (false, false, ..240) => 8,
        (false, false, _) => 32,
    }
}

#[wasm_bindgen]
impl SendSession {
    /// `read(index) -> Uint8Array` returns a segment (0 = meta). `qr_version`
    /// 0 picks the code size from the transfer size.
    #[wasm_bindgen(constructor)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session: &str,
        flags: u8,
        seg_shift: u8,
        meta_len: u32,
        body_len: f64,
        read: Function,
        qr_version: u8,
        ec: &str,
        redundancy: f64,
    ) -> JsResult<SendSession> {
        let params = if qr_version == 0 {
            qr::auto_params(meta_len, body_len as u64)
        } else {
            qr_params(qr_version, ec)?
        };
        let symbol_size = params.symbol_size();
        if meta_len as u64 > fec::max_segment_len(symbol_size) {
            return Err(js_err("the file list is too large for this QR density"));
        }
        let layout = SessionLayout {
            session_id: u32::from_str_radix(session, 16).map_err(js_err)?,
            flags,
            seg_shift,
            meta_len,
            body_len: body_len as u64,
            symbol_size,
        };
        let config = ScheduleConfig {
            redundancy,
            ..ScheduleConfig::default()
        };
        let source = JsSource(read);
        Ok(SendSession {
            sender: Sender::new(layout, source.clone(), config.clone(), None),
            direct: None,
            link_records: 0,
            tuner: None,
            config,
            receiver_seen: false,
            source,
            params,
            frames: 0,
            asking: false,
            hearing: false,
            colors: 0,
            link: Vec::new(),
            since_extras: 0,
            offer_since: 0.0,
            extra_turn_due: Recurring::new(0),
            extra_turn: 0,
        })
    }

    /// The next `n` codes as one array of `n × width × width` modules (1 = dark).
    #[wasm_bindgen(js_name = nextBatch)]
    pub fn next_batch(&mut self, n: usize) -> JsResult<Uint8Array> {
        let w = self.params.modules();
        let mut out = Vec::with_capacity(n * w * w);
        for _ in 0..n {
            let text = self.next_code()?;
            let m = qr::render(&text, self.params).map_err(js_err)?;
            out.extend(m.modules.into_iter().map(u8::from));
        }
        self.frames += n as u64;
        Ok(Uint8Array::from(&out[..]))
    }

    /// Up to `n` records for a network connection: `{ count, data }` with
    /// `data` one message of packed records (frames in binary), or with
    /// `binary` false `{ count, texts }`, the same as codes in text form.
    /// These are frames of the same transfer in much larger symbols than a
    /// QR code holds, each sent once. `count` is 0 when everything was sent
    /// and the receiver's next feedback has to tell what else is wanted;
    /// `more` asks for more regardless (the feedback is taking too long).
    #[wasm_bindgen(js_name = nextLink)]
    pub fn next_link(&mut self, n: usize, binary: bool, more: bool) -> JsResult<Object> {
        let notice = self.asking.then(|| self.notice());
        let Some(direct) = &mut self.direct else {
            return Err(js_err("no connection is up"));
        };
        if more {
            direct.send_more();
        }
        let mut packed = Vec::new();
        let texts = Array::new();
        let mut count = 0u32;
        while (count as usize) < n {
            let frame = match &notice {
                Some(notice) if self.link_records.is_multiple_of(LINK_NOTICE_EVERY) => {
                    if binary {
                        direct::pack(&mut packed, notice.as_bytes());
                    } else {
                        texts.push(&notice.as_str().into());
                    }
                    None
                }
                _ => match direct.next_frame().map_err(js_err)? {
                    Some(frame) => Some(frame),
                    None => break,
                },
            };
            if let Some(frame) = frame {
                if binary {
                    direct::pack(&mut packed, &frame.encode());
                } else {
                    texts.push(&frame.to_qr_text().into());
                }
            }
            self.link_records += 1;
            count += 1;
        }
        let out = Object::new();
        set(&out, "count", count);
        if binary {
            set(&out, "data", Uint8Array::from(&packed[..]));
        } else {
            set(&out, "texts", texts);
        }
        Ok(out)
    }

    /// Characters one code of this stream holds at most.
    #[wasm_bindgen(getter, js_name = codeChars)]
    pub fn code_chars(&self) -> usize {
        qrsend_core::base45::encoded_len(frame::OVERHEAD + self.sender.layout().symbol_size)
    }

    /// Whether a network connection is carrying `nextLink` records right
    /// now. While it does, the picture codes start from the end of the
    /// transfer, so the two channels bring different parts instead of the
    /// same ones. A connection that comes up (again) starts from what the
    /// receiver is known to lack: what was on its way through an earlier
    /// one may never have arrived.
    #[wasm_bindgen(js_name = setTextChannelUp)]
    pub fn set_text_channel_up(&mut self, up: bool) {
        self.sender.set_backwards(up);
        self.link_records = 0;
        self.direct = up.then(|| self.new_direct());
    }

    /// Link codes (see `linkSplit`) to repeat in the stream until replaced;
    /// an empty list stops them.
    #[wasm_bindgen(js_name = setLinkCodes)]
    pub fn set_link_codes(&mut self, codes: Vec<String>) {
        if codes != self.link {
            self.link = codes;
            self.since_extras = 0;
            self.offer_since = js_sys::Date::now();
            self.extra_turn_due.soon();
        }
    }

    /// The next frame as QR text (for tests).
    #[wasm_bindgen(js_name = nextText)]
    pub fn next_text(&mut self) -> JsResult<String> {
        self.frames += 1;
        Ok(self.sender.next_frame().map_err(js_err)?.to_qr_text())
    }

    /// `{ version, ec, modules, symbolSize }`
    pub fn params(&self) -> JsResult<JsValue> {
        to_js(&params_info(self.params))
    }

    #[wasm_bindgen(getter, js_name = framesPerPass)]
    pub fn frames_per_pass(&self) -> f64 {
        self.sender.frames_per_pass() as f64
    }

    #[wasm_bindgen(getter)]
    pub fn frames(&self) -> f64 {
        self.frames as f64
    }

    #[wasm_bindgen(getter)]
    pub fn pass(&self) -> f64 {
        self.sender.pass() as f64
    }

    /// Takes a resume code read off the receiver's screen (`QSR1-…`): from
    /// now on only the segments it lists are sent, each from its end (a
    /// receiver that is continuing mostly has their beginnings). Returns how
    /// many body segments that is. An error when the code is for another
    /// transfer.
    pub fn resume(&mut self, code: &str) -> JsResult<u32> {
        let code = ResumeCode::decode(code.trim()).map_err(js_err)?;
        let layout = *self.sender.layout();
        if code.session_id != layout.session_id {
            return Err(js_err(format!(
                "This resume code is for another transfer ({}, not {}). It fits only when the very same data is sent again, unencrypted.",
                session_hex(code.session_id),
                session_hex(layout.session_id)
            )));
        }
        let only: Vec<u32> = code
            .segments
            .iter()
            .copied()
            .filter(|&i| i != META_INDEX && i <= layout.seg_count())
            .collect();
        let mut sender = Sender::new(
            layout,
            self.source.clone(),
            self.config.clone(),
            Some(&only),
        );
        sender.set_from_the_end(true);
        if let Some(feedback) = self.sender.feedback() {
            sender.apply_feedback(feedback.clone());
        }
        self.sender = sender;
        self.receiver_seen = true;
        Ok(only.len() as u32)
    }

    /// Lets the session choose how the codes are shown, from the receiver's
    /// feedback: `levels` are the codes per picture of every layout the
    /// screen offers (fewest first), `scales` the size of a dot on the
    /// screen in each of them, `fps` and `level` the setting to start from.
    /// `applyFeedback` then reports the setting to use. An empty `levels`
    /// turns this off.
    #[wasm_bindgen(js_name = setTuner)]
    pub fn set_tuner(
        &mut self,
        levels: Vec<u32>,
        scales: Vec<f64>,
        fps: f64,
        level: usize,
        now: f64,
    ) {
        let setting = tune::Setting { fps, level };
        match &mut self.tuner {
            _ if levels.is_empty() => self.tuner = None,
            Some(tuner) if tuner.levels() == levels => tuner.set(now, setting),
            _ => self.tuner = Some(tune::Tuner::new(levels, setting).with_scales(scales)),
        }
    }

    /// The colors the codes are being stacked in (bit 0 red, 1 green, 2
    /// blue; 0: black and white). The receiver is told through notices: it
    /// cannot always tell by looking.
    #[wasm_bindgen(js_name = setColors)]
    pub fn set_colors(&mut self, colors: u8) {
        if colors != self.colors {
            self.since_extras = 0;
            self.extra_turn_due.soon();
        }
        self.colors = colors & 0b111;
    }

    /// Tells the receiver (through notices mixed into the stream) whether
    /// this sender can read feedback codes.
    #[wasm_bindgen(js_name = askForFeedback)]
    pub fn ask_for_feedback(&mut self, on: bool, by_sound: bool) {
        if on && (!self.asking || by_sound != self.hearing) {
            self.since_extras = 0;
            self.extra_turn_due.soon();
        }
        self.asking = on;
        self.hearing = on && by_sound;
    }

    /// Takes a feedback code shown by the receiver (`QSF1-…`) into account:
    /// only what it still lacks is sent from now on. Returns
    /// `{ complete, remainingBytes, totalBytes, frames }`, or null when the
    /// text is not feedback for this transfer.
    ///
    /// `link_taken`: for feedback that came through the network connection,
    /// the number of records the receiver had taken in from it by then.
    /// `now`: the time in seconds (from any fixed start). With `setTuner`,
    /// the result also has `fps` and `level` when the setting should change.
    #[wasm_bindgen(js_name = applyFeedback)]
    pub fn apply_feedback(
        &mut self,
        text: &str,
        link_taken: Option<f64>,
        now: f64,
    ) -> JsResult<JsValue> {
        let Ok(feedback) = Feedback::decode(text) else {
            return Ok(JsValue::NULL);
        };
        if let Some(direct) = &mut self.direct {
            let settled = link_taken.is_some_and(|n| n as u64 >= self.link_records);
            direct.apply_feedback(&feedback, settled);
        }
        if !self.sender.apply_feedback(feedback) {
            return Ok(JsValue::NULL);
        }
        // A receiver whose first report counts more codes than this sender
        // has shown is continuing something it began earlier: what it has of
        // the unfinished segments is their beginnings, so the rest goes out
        // from their ends. (Without any report, everything is sent the usual
        // way: nothing is known about who is watching.)
        if !self.receiver_seen {
            self.receiver_seen = true;
            let reported = self.sender.feedback().map_or(0, |f| f.frames);
            if reported > self.frames + 20 {
                self.sender.set_from_the_end(true);
            }
        }
        let f = self.sender.feedback().expect("just applied");
        let layout = self.sender.layout();
        let total = layout.meta_len as u64 + layout.body_len;
        // The receiver counts what is left in codes of the size it mostly
        // gets (which depends on the channel); bytes mean the same everywhere.
        let size = match f.symbol_size {
            0 => layout.symbol_size as u64,
            n => n as u64,
        };
        let remaining = if f.complete {
            0
        } else {
            (f.remaining_symbols * size).min(total)
        };
        // The count of codes read says how well the screen gets through,
        // unless a connection is bringing codes of its own.
        let setting = match &mut self.tuner {
            Some(tuner) if self.direct.is_none() && !f.complete => {
                // What the receiver's camera reports can settle a lot at
                // once; after that, the count of codes read guides the rest.
                let (reads, dot) = (f.camera.reads_tenths, f.camera.dot_tenths);
                tuner
                    .hint(now, reads as f64 / 10.0, dot as f64 / 10.0)
                    .or_else(|| tuner.observe(now, self.frames, f.frames))
            }
            _ => None,
        };
        to_js(&ReceiverReport {
            complete: f.complete,
            remaining_bytes: remaining as f64,
            total_bytes: total as f64,
            frames: f.frames as f64,
            fps: setting.map(|s| s.fps),
            level: setting.map(|s| s.level as u32),
            read_share: self.tuner.as_ref().map(|t| t.ratio()),
            colors: f.camera.colors,
        })
    }

    /// The receiver's feedback is out of view. `forget` false: for a moment
    /// (keep leaving out what it has, but do not wait for answers). `forget`
    /// true: for long (assume nothing, send everything again).
    #[wasm_bindgen(js_name = receiverSilent)]
    pub fn receiver_silent(&mut self, forget: bool) {
        if forget {
            self.sender.forget_receiver();
            if self.direct.is_some() {
                // The same connection (its count of records goes on), but
                // nothing is taken for received any more.
                self.direct = Some(self.new_direct());
            }
        } else {
            self.sender.receiver_quiet();
        }
    }
}

impl Receive {
    fn push_text(&mut self, text: &str, out: &mut PushResult) {
        if text.starts_with(feedback::NOTICE_PREFIX) {
            if let Ok(notice) = SenderNotice::decode(text) {
                self.feedback_for = notice.wants_feedback.then_some(notice.session_id);
                self.feedback_by_sound = notice.wants_feedback && notice.hears_sound;
                self.sender_colors = Some((notice.session_id, notice.colors));
            }
        } else if let Ok(frame) = Frame::from_qr_text(text) {
            self.push_frame(frame, out);
        }
    }

    fn push_frame(&mut self, frame: Frame, out: &mut PushResult) {
        let index = frame.header.seg_index;
        let useful = self.rx.stats().1;
        self.push_events(frame, out);
        out.kept = (self.rx.stats().1 > useful && !self.rx.is_done(index)).then_some(index);
    }

    fn push_events(&mut self, frame: Frame, out: &mut PushResult) {
        for ev in self.rx.push(frame) {
            match ev {
                Event::Locked(p) => out.locked = Some(session_hex(p.session_id)),
                Event::ForeignSession(id) => out.foreign = Some(session_hex(id)),
                Event::Inconsistent => {}
                Event::Completed { index, data } => {
                    if index != META_INDEX && !self.matches_manifest(index, &data) {
                        self.rx.reset(index);
                        out.rejected.push(index);
                    } else {
                        out.completed.push(index);
                        self.completed.push((index, data));
                    }
                }
            }
        }
    }
}

impl SendSession {
    /// The next code of the stream: a data frame, or now and then something
    /// else the receiver should know (a notice, a link offer).
    fn next_code(&mut self) -> JsResult<String> {
        if let Some(extra) = self.extra() {
            return Ok(extra);
        }
        Ok(self.sender.next_frame().map_err(js_err)?.to_qr_text())
    }

    /// The stream for a network connection, starting from what the receiver
    /// is known to lack.
    fn new_direct(&self) -> DirectSender<JsSource> {
        let layout = SessionLayout {
            symbol_size: WIDE_SYMBOL_SIZE,
            ..*self.sender.layout()
        };
        DirectSender::new(layout, self.source.clone(), self.sender.feedback())
    }

    fn notice(&self) -> String {
        SenderNotice {
            session_id: self.sender.layout().session_id,
            wants_feedback: self.asking,
            hears_sound: self.hearing,
            colors: self.colors,
        }
        .encode()
    }

    fn extra(&mut self) -> Option<String> {
        let offering = !self.link.is_empty();
        let greeting = greeting(js_sys::Date::now() - self.offer_since, offering);
        self.sender.set_meta_urgent(greeting);
        // A notice says that feedback is taken, and in which colors the codes
        // are stacked: worth saying when either is the case.
        let noticing = self.asking || self.colors != 0;
        let count = noticing as usize + self.link.len();
        if count == 0 {
            return None;
        }
        let shown = self.since_extras;
        self.since_extras += 1;
        let answered = self.sender.feedback().is_some();
        // Never at a fixed distance: see `Recurring`.
        if !self
            .extra_turn_due
            .due(extra_interval(shown, offering, answered, greeting))
        {
            return None;
        }
        let parts = self.link.len();
        if greeting {
            // The offer twice for every notice: it is what a newcomer needs.
            let turn = self.extra_turn % (2 * parts + noticing as usize);
            self.extra_turn = self.extra_turn.wrapping_add(1);
            return Some(if turn < 2 * parts {
                self.link[turn % parts].clone()
            } else {
                self.notice()
            });
        }
        let turn = self.extra_turn % count;
        self.extra_turn = self.extra_turn.wrapping_add(1);
        if noticing && turn == 0 {
            return Some(self.notice());
        }
        Some(self.link[turn - noticing as usize].clone())
    }
}

/// A feedback code as the bytes to send through a channel that carries bytes
/// (sound); null when the text is not a feedback code.
#[wasm_bindgen(js_name = feedbackBytes)]
pub fn feedback_bytes(code: &str) -> Option<Vec<u8>> {
    Feedback::decode(code).ok().map(|f| f.to_bytes())
}

/// The feedback code those bytes stand for; null when they are damaged.
#[wasm_bindgen(js_name = feedbackCode)]
pub fn feedback_code(bytes: &[u8]) -> Option<String> {
    Feedback::from_bytes(bytes).ok().map(|f| f.encode())
}

/// A short message as sound: samples in -1..1 at `sample_rate` (see
/// `qrsend_core::sound`). At most 255 bytes.
#[wasm_bindgen(js_name = soundEncode)]
pub fn sound_encode(payload: &[u8], sample_rate: f32) -> JsResult<Vec<f32>> {
    if payload.len() > sound::MAX_PAYLOAD {
        return Err(js_err("too long for a sound message"));
    }
    Ok(sound::encode(payload, sample_rate))
}

/// Listens to microphone samples for sound messages.
#[wasm_bindgen]
pub struct SoundDecoder(sound::Decoder);

#[wasm_bindgen]
impl SoundDecoder {
    #[wasm_bindgen(constructor)]
    pub fn new(sample_rate: f32) -> SoundDecoder {
        SoundDecoder(sound::Decoder::new(sample_rate))
    }

    /// Adds samples; returns the messages (Uint8Array each) they complete.
    pub fn push(&mut self, samples: &[f32]) -> Array {
        self.0
            .push(samples)
            .iter()
            .map(|m| JsValue::from(Uint8Array::from(&m[..])))
            .collect()
    }
}

/// Splits a link message (`kind` 1 = offer, 2 = answer; `id` tells messages
/// of one kind apart) into codes of at most `max_chars` characters.
#[wasm_bindgen(js_name = linkSplit)]
pub fn link_split(
    session: &str,
    kind: u8,
    id: u8,
    payload: &[u8],
    max_chars: usize,
) -> JsResult<Vec<String>> {
    let session_id = u32::from_str_radix(session, 16).map_err(js_err)?;
    link::split(session_id, kind, id, payload, max_chars).map_err(js_err)
}

/// Parses one link code: `{ session, kind, id, part, parts, payload }`, or
/// null when the text is not a (valid) link code.
#[wasm_bindgen(js_name = linkParse)]
pub fn link_parse(text: &str) -> JsResult<JsValue> {
    let Ok(p) = LinkPart::decode(text) else {
        return Ok(JsValue::NULL);
    };
    let out = Object::new();
    let set = |k: &str, v: JsValue| Reflect::set(&out, &k.into(), &v).map(drop);
    set("session", session_hex(p.session_id).into())
        .and_then(|_| set("kind", p.kind.into()))
        .and_then(|_| set("id", p.id.into()))
        .and_then(|_| set("part", p.part.into()))
        .and_then(|_| set("parts", p.parts.into()))
        .and_then(|_| set("payload", Uint8Array::from(&p.payload[..]).into()))
        .map_err(|_| js_err("cannot build the result"))?;
    Ok(out.into())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReceiverReport {
    complete: bool,
    remaining_bytes: f64,
    total_bytes: f64,
    frames: f64,
    fps: Option<f64>,
    level: Option<u32>,
    read_share: Option<f64>,
    /// What the receiver's camera makes of the colors (see
    /// `feedback::Camera::colors`; 0: not told).
    colors: u8,
}

// ---------------------------------------------------------------- receiving

#[derive(Serialize, Default)]
struct PushResult {
    /// Session id when this frame locked the receiver.
    locked: Option<String>,
    foreign: Option<String>,
    /// Segments completed by this push (data available via `takeCompleted`).
    completed: Vec<u32>,
    /// Segments that failed verification and will be received again.
    rejected: Vec<u32>,
    /// Records in the message (`pushPacked`).
    records: u32,
    /// The segment this code brought something new for, if that segment is
    /// still incomplete (`push` only): worth keeping for a later continuation.
    kept: Option<u32>,
}

#[derive(Serialize)]
struct EntryInfo {
    path: String,
    dir: bool,
    size: f64,
}

#[derive(Serialize)]
struct Info {
    session: Option<String>,
    encrypted: bool,
    total: usize,
    done: usize,
    complete: bool,
    kind: Option<&'static str>,
    summary: Option<String>,
    plain_length: Option<f64>,
    wire_length: Option<f64>,
    sender_name: Option<String>,
    /// "trusted" | "unverified" | "unsigned"
    sender_status: Option<&'static str>,
    sender: Option<String>,
    /// A trusted sender is known here with its post-quantum keys (and so
    /// signed with both schemes); false: with its older keys only.
    sender_pq: bool,
    /// Those are its strongest keys (ML-DSA-87 and SLH-DSA signed as well);
    /// false: its earlier ones (ML-DSA-65 alone), or none.
    sender_strongest: bool,
    /// Of an encrypted transfer whose file list is open: "fs", "pq" or
    /// "older" (see `SendInfo`).
    protection: Option<&'static str>,
    /// Its post-quantum part takes the earlier keys (ML-KEM-768).
    protection_earlier: bool,
    entries: Vec<EntryInfo>,
    frames: f64,
    useful: f64,
    /// Bytes on the wire in total and still missing, and about how many more
    /// codes that takes. Null until the first code has been read.
    total_bytes: Option<f64>,
    remaining_bytes: Option<f64>,
    total_codes: Option<f64>,
    remaining_codes: Option<f64>,
    /// While the file list is on its way: codes of it read, and needed.
    list_have: Option<u32>,
    list_need: Option<u32>,
}

/// One incoming transfer. Segment data is not kept here: completed segments
/// are taken with `takeCompleted` and stored by the caller.
#[wasm_bindgen]
pub struct Receive {
    rx: Receiver,
    keys: Keys,
    trusted: Vec<DevicePublic>,
    manifest: Option<Manifest>,
    signer: Option<[u8; 32]>,
    /// What protects the transfer, if it is encrypted (known with the file
    /// list), and whether with the earlier post-quantum keys.
    protection: Option<(crypto::Protection, bool)>,
    completed: Vec<(u32, Vec<u8>)>,
    /// Session whose sender asked for feedback codes.
    feedback_for: Option<u32>,
    /// That sender also listens for feedback as sound.
    feedback_by_sound: bool,
    /// What the sender of a session said about its colors.
    sender_colors: Option<(u32, u8)>,
}

#[wasm_bindgen]
impl Receive {
    /// `session`: only accept this session id (hex), e.g. when resuming.
    #[wasm_bindgen(constructor)]
    pub fn new(session: Option<String>) -> JsResult<Receive> {
        let mut rx = Receiver::new();
        if let Some(s) = session {
            rx = rx.expect_session(u32::from_str_radix(&s, 16).map_err(js_err)?);
        }
        Ok(Receive {
            rx,
            keys: Keys::None,
            trusted: Vec::new(),
            manifest: None,
            signer: None,
            protection: None,
            completed: Vec::new(),
            feedback_for: None,
            feedback_by_sound: false,
            sender_colors: None,
        })
    }

    /// Decrypt with an identity held in WebAssembly (legacy).
    #[wasm_bindgen(js_name = setIdentity)]
    pub fn set_identity(&mut self, identity: &Identity) -> JsResult<()> {
        self.keys = Keys::Legacy(Box::new(
            DeviceIdentity::parse(&identity.inner.to_secret_string()).map_err(js_err)?,
        ));
        Ok(())
    }

    /// Decrypt with shared secrets computed elsewhere: first this device's
    /// X25519 public key, then one `addSecret` per stanza key.
    /// `pq_seeds`: this device's post-quantum keys, for what was encrypted
    /// with both schemes.
    #[wasm_bindgen(js_name = setPublicKey)]
    pub fn set_public_key(
        &mut self,
        x25519_public: &[u8],
        pq_seeds: Option<Vec<u8>>,
    ) -> JsResult<()> {
        self.keys = Keys::Shared(Box::new(SharedSecrets {
            our_public: key32(x25519_public, "X25519 key")?,
            secrets: Vec::new(),
            pq: pq_seeds.as_deref().map(pq_secret).transpose()?,
            once: Vec::new(),
        }));
        Ok(())
    }

    /// A one-time key this device showed and is not done with: what was
    /// encrypted to it opens with it. (After the keys were set.)
    #[wasm_bindgen(js_name = addOneTime)]
    pub fn add_one_time(&mut self, secret: &[u8]) -> JsResult<()> {
        let secret = OnceSecret::from_bytes(secret).ok_or_else(|| js_err("bad one-time key"))?;
        match &mut self.keys {
            Keys::Shared(shared) => shared.once.push(secret),
            Keys::Legacy(identity) => identity.hold_once(secret),
            Keys::None => {}
        }
        Ok(())
    }

    #[wasm_bindgen(js_name = addSecret)]
    pub fn add_secret(&mut self, ephemeral_key: &[u8], shared_secret: &[u8]) -> JsResult<()> {
        let Keys::Shared(s) = &mut self.keys else {
            return Err(js_err("setPublicKey() first"));
        };
        s.secrets.push((
            key32(ephemeral_key, "ephemeral key")?,
            key32(shared_secret, "shared secret")?,
        ));
        Ok(())
    }

    /// Trusted device IDs (with display names) for sender verification.
    #[wasm_bindgen(js_name = addTrusted)]
    pub fn add_trusted(&mut self, device_id: &str, name: &str) -> JsResult<()> {
        let mut p = DevicePublic::parse(device_id).map_err(js_err)?;
        p.name = name.to_string();
        self.trusted.push(p);
        Ok(())
    }

    /// Restores a saved session's parameters; then `markDone` what is stored.
    pub fn restore(
        &mut self,
        session: &str,
        flags: u8,
        seg_shift: u8,
        seg_count: u32,
    ) -> JsResult<()> {
        let session_id = u32::from_str_radix(session, 16).map_err(js_err)?;
        self.rx.restore(SessionParams {
            session_id,
            flags,
            seg_shift,
            seg_count,
        });
        Ok(())
    }

    #[wasm_bindgen(js_name = markDone)]
    pub fn mark_done(&mut self, index: u32) {
        self.rx.mark_done(index);
    }

    /// Forget a stored segment (it failed verification).
    #[wasm_bindgen(js_name = resetSegment)]
    pub fn reset_segment(&mut self, index: u32) {
        self.rx.reset(index);
    }

    /// Session parameters `{ session, flags, segShift, segCount }` once locked.
    pub fn params(&self) -> JsResult<JsValue> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct P {
            session: String,
            flags: u8,
            seg_shift: u8,
            seg_count: u32,
        }
        match self.rx.params() {
            None => Ok(JsValue::NULL),
            Some(p) => to_js(&P {
                session: session_hex(p.session_id),
                flags: p.flags,
                seg_shift: p.seg_shift,
                seg_count: p.seg_count,
            }),
        }
    }

    /// Feeds one decoded QR text. Completed segments (including meta, index
    /// 0) are queued for `takeCompleted`; body segments are verified here
    /// when the manifest is already known.
    pub fn push(&mut self, text: &str) -> JsResult<JsValue> {
        let mut out = PushResult::default();
        self.push_text(text, &mut out);
        to_js(&out)
    }

    /// Feeds one message of packed records from a network connection (see
    /// `SendSession::nextLink`); the result is that of `push` for all of
    /// them together, with `records` the number of records in the message.
    #[wasm_bindgen(js_name = pushPacked)]
    pub fn push_packed(&mut self, message: &[u8]) -> JsResult<JsValue> {
        let mut out = PushResult::default();
        for record in direct::unpack(message) {
            out.records += 1;
            match Record::parse(record) {
                Record::Frame(frame) => self.push_frame(frame, &mut out),
                Record::Text(text) => self.push_text(text, &mut out),
                Record::Unreadable => {}
            }
        }
        to_js(&out)
    }

    /// Completed segments since the last call: `[{ index, data }]` (to store).
    #[wasm_bindgen(js_name = takeCompleted)]
    pub fn take_completed(&mut self) -> Array {
        self.completed
            .drain(..)
            .map(|(index, data)| {
                let o = Object::new();
                set(&o, "index", index);
                set(&o, "data", Uint8Array::from(&data[..]));
                JsValue::from(o)
            })
            .collect()
    }

    /// Frames of this transfer that brought something new, so far.
    #[wasm_bindgen(getter)]
    pub fn useful(&self) -> f64 {
        self.rx.stats().1 as f64
    }

    #[wasm_bindgen(js_name = hasManifest)]
    pub fn has_manifest(&self) -> bool {
        self.manifest.is_some()
    }

    /// Decrypts and checks the meta segment. For encrypted transfers the keys
    /// must have been provided (`setIdentity`, or `setPublicKey` + one
    /// `addSecret` per `stanzaKeys(meta)`).
    ///
    /// Returns null when it opened. A text says why it is of no use although
    /// another copy may be: it is damaged or was tampered with (the segment
    /// is then collected anew, see `resetSegment`). An error is final: this
    /// device cannot open the transfer.
    #[wasm_bindgen(js_name = openMeta)]
    pub fn open_meta(&mut self, meta: &[u8]) -> JsResult<Option<String>> {
        let p = *self.rx.params().ok_or_else(|| js_err("no session"))?;
        let encrypted = p.flags & FLAG_ENCRYPTED != 0;
        let opened = match crypto::open_meta(meta, p.session_id, encrypted, self.keys.as_age()) {
            Ok(opened) => opened,
            Err(OpenMetaError::NoIdentity) => {
                return Err(js_err(
                    "This transfer is encrypted. Create your device ID first.",
                ));
            }
            Err(OpenMetaError::NotForUs) => {
                return Err(js_err("This transfer is encrypted for another device."));
            }
            Err(e) => return Ok(Some(e.to_string())),
        };
        // A device known with its post-quantum keys signs with both
        // schemes, always: with the older one alone, this is not it.
        let known = opened
            .signer
            .and_then(|key| self.trusted.iter().find(|t| t.verifying.to_bytes() == key));
        if known.is_some_and(|device| opened.check(device) == Signed::Downgraded) {
            return Ok(Some(OpenMetaError::Downgraded.to_string()));
        }
        let m = opened.manifest;
        if m.body.length.div_ceil(1 << p.seg_shift) != p.seg_count as u64
            || m.body.segment_blake3.len() != p.seg_count as usize
        {
            return Ok(Some("manifest does not match the transfer layout".into()));
        }
        self.manifest = Some(m);
        self.signer = opened.signer;
        self.protection = match encrypted {
            true => crypto::protection(meta)
                .ok()
                .map(|p| (p, crypto::earlier_keys(meta))),
            false => None,
        };
        Ok(None)
    }

    fn matches_manifest(&self, index: u32, data: &[u8]) -> bool {
        match &self.manifest {
            Some(m) => m
                .body
                .segment_blake3
                .get(index as usize - 1)
                .is_some_and(|h| *h == segment_hash(data)),
            None => true,
        }
    }

    /// Whether a stored body segment matches the manifest (true while the
    /// manifest is unknown). For segments stored before the manifest arrived.
    #[wasm_bindgen(js_name = verifySegment)]
    pub fn verify_segment(&self, index: u32, data: &[u8]) -> bool {
        index != META_INDEX && self.matches_manifest(index, data)
    }

    /// Byte length of a body segment according to the manifest.
    #[wasm_bindgen(js_name = segmentLength)]
    pub fn segment_length(&self, index: u32) -> JsResult<f64> {
        let (m, p) = self.manifest_and_params()?;
        let nominal = 1u64 << p.seg_shift;
        let start = (index as u64 - 1) * nominal;
        Ok(m.body.length.saturating_sub(start).min(nominal) as f64)
    }

    fn manifest_and_params(&self) -> JsResult<(&Manifest, SessionParams)> {
        Ok((
            self.manifest
                .as_ref()
                .ok_or_else(|| js_err("the file list has not arrived yet"))?,
            *self.rx.params().ok_or_else(|| js_err("no session"))?,
        ))
    }

    pub fn info(&self) -> JsResult<JsValue> {
        let p = self.rx.params();
        let m = self.manifest.as_ref();
        let (sender_status, sender, sender_level) = match (m, self.signer) {
            (None, _) => (None, None, None),
            (Some(_), None) => (Some("unsigned"), None, None),
            (Some(_), Some(key)) => {
                match self.trusted.iter().find(|t| t.verifying.to_bytes() == key) {
                    Some(t) => (Some("trusted"), Some(t.name.clone()), t.level()),
                    None => (Some("unverified"), Some(crypto::key_id(&key)), None),
                }
            }
        };
        let (frames, useful, _) = self.rx.stats();
        let progress = self.rx.progress();
        let list = self
            .rx
            .partial()
            .into_iter()
            .find(|part| part.0 == META_INDEX);
        to_js(&Info {
            session: p.map(|p| session_hex(p.session_id)),
            encrypted: p.is_some_and(|p| p.flags & FLAG_ENCRYPTED != 0),
            total: self.rx.segment_total(),
            done: self.rx.completed_count(),
            complete: self.is_complete(),
            kind: m.map(|m| match m.kind {
                Kind::Text => "text",
                Kind::Files => "files",
            }),
            summary: m.map(summary),
            plain_length: m.map(|m| m.body.plain_length as f64),
            wire_length: m.map(|m| m.body.length as f64),
            sender_name: m.and_then(|m| m.sender_name.clone()),
            sender_status,
            sender,
            sender_pq: sender_level.is_some(),
            sender_strongest: sender_level == Some(Level::Strongest),
            protection: m.and(self.protection).map(|p| p.0.word()),
            protection_earlier: m.and(self.protection).is_some_and(|p| p.1),
            entries: m
                .map(|m| {
                    m.entries
                        .iter()
                        .map(|e| EntryInfo {
                            path: e.path.clone(),
                            dir: e.kind == EntryType::Dir,
                            size: e.file_size() as f64,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            frames: frames as f64,
            useful: useful as f64,
            total_bytes: progress.map(|p| p.total_bytes as f64),
            remaining_bytes: progress.map(|p| p.remaining_bytes as f64),
            total_codes: progress.map(|p| p.total_symbols as f64),
            remaining_codes: progress.map(|p| p.remaining_symbols as f64),
            list_have: list.map(|l| l.1.min(l.2)),
            list_need: list.map(|l| l.2),
        })
    }

    /// All segments received and the manifest opened. (The caller must also
    /// have verified segments it stored before the manifest arrived.)
    #[wasm_bindgen(js_name = isComplete)]
    pub fn is_complete(&self) -> bool {
        self.rx.is_complete() && self.manifest.is_some()
    }

    /// What the camera reading the codes makes of them: pictures read per
    /// second, and camera pixels per dot of the codes (0: unknown). Goes
    /// into the feedback, for a sender that adjusts to it.
    #[wasm_bindgen(js_name = setCamera)]
    pub fn set_camera(&mut self, reads: f64, dot: f64, colors: u8) {
        let tenths = |v: f64| (v * 10.0).round().clamp(0.0, 10_000.0) as u32;
        self.rx.set_camera(feedback::Camera {
            reads_tenths: tenths(reads),
            dot_tenths: tenths(dot),
            colors: colors & 0x3f,
        });
    }

    /// A feedback code (`QSF1-…`) telling the sender what is still missing;
    /// null unless the sender of this transfer asked for feedback.
    /// `complete` is the caller's verdict that everything is received,
    /// verified and stored.
    pub fn feedback(&mut self, complete: bool) -> Option<String> {
        if self.feedback_for? != self.rx.params()?.session_id {
            return None;
        }
        Some(self.rx.feedback(complete)?.encode())
    }

    /// Whether the sender of this transfer listens for feedback as sound.
    /// The colors the sender of this transfer says its codes are stacked in
    /// (bit 0 red, 1 green, 2 blue; 0: black and white); -1 when it has not
    /// said.
    #[wasm_bindgen(getter, js_name = senderColors)]
    pub fn sender_colors(&self) -> i32 {
        match (self.sender_colors, self.rx.params()) {
            (Some((session, colors)), Some(p)) if session == p.session_id => colors as i32,
            _ => -1,
        }
    }

    #[wasm_bindgen(getter, js_name = feedbackBySound)]
    pub fn feedback_by_sound(&self) -> bool {
        self.feedback_by_sound
            && self
                .rx
                .params()
                .is_some_and(|p| self.feedback_for == Some(p.session_id))
    }

    /// Resume code for the segments still missing.
    #[wasm_bindgen(js_name = resumeCode)]
    pub fn resume_code(&self) -> Option<String> {
        let p = self.rx.params()?;
        let missing = self.rx.missing();
        (!missing.is_empty()).then(|| ResumeCode::new(p.session_id, missing).encode())
    }

    /// Streams the stored body through decryption, decompression and
    /// unpacking, verifying everything on the way.
    ///
    /// `read(index) -> Uint8Array` returns body segment `index` (1-based).
    /// `sink` receives `dir(path)`, `begin(path, size, mtimeMs | undefined)`,
    /// `write(Uint8Array)`, `end()` for files, or `text(string)` for a text.
    /// For encrypted transfers the body's own stanza keys
    /// (`stanzaKeys(first segment)`) must have been added.
    /// Returns "text" or "files".
    pub fn extract(&self, read: Function, sink: Object) -> JsResult<String> {
        let (m, p) = self.manifest_and_params()?;
        if !self.rx.is_complete() {
            return Err(js_err("not complete"));
        }
        // The whole body once more against the sender's checksum.
        let mut hasher = blake3::Hasher::new();
        io::copy(
            &mut SegmentReader::new(read.clone(), p.seg_count),
            &mut hasher,
        )
        .map_err(js_err)?;
        if hasher.finalize().to_hex().as_str() != m.body.blake3 {
            return Err(js_err("received data does not match the sender's checksum"));
        }
        let body = BufReader::with_capacity(1 << 20, SegmentReader::new(read, p.seg_count));
        let payload: Box<dyn BufRead> = if p.flags & FLAG_ENCRYPTED != 0 {
            let keys = self
                .keys
                .as_age()
                .ok_or_else(|| js_err("no identity to decrypt with"))?;
            Box::new(BufReader::with_capacity(
                1 << 20,
                crypto::decrypt_reader(body, keys).map_err(js_err)?,
            ))
        } else {
            Box::new(body)
        };
        match m.kind {
            Kind::Text => {
                let text = qrsend_core::payload::unpack_text(m, payload).map_err(js_err)?;
                call(&sink, "text", &[text.into()]).map_err(js_err)?;
                Ok("text".into())
            }
            Kind::Files => {
                qrsend_core::payload::unpack(m, payload, &mut JsSink(sink)).map_err(js_err)?;
                Ok("files".into())
            }
        }
    }
}

/// Reads body segments 1..=count in order through a JavaScript callback.
struct SegmentReader {
    read: Function,
    next: u32,
    count: u32,
    current: Vec<u8>,
    pos: usize,
}

impl SegmentReader {
    fn new(read: Function, count: u32) -> Self {
        SegmentReader {
            read,
            next: 1,
            count,
            current: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for SegmentReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.current.len() {
            if self.next > self.count {
                return Ok(0);
            }
            let value = self
                .read
                .call1(&JsValue::NULL, &self.next.into())
                .map_err(io_err)?;
            self.current = Uint8Array::new(&value).to_vec();
            self.pos = 0;
            self.next += 1;
        }
        let n = buf.len().min(self.current.len() - self.pos);
        buf[..n].copy_from_slice(&self.current[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn call(target: &Object, method: &str, args: &[JsValue]) -> io::Result<()> {
    let f: Function = Reflect::get(target, &method.into()).map_err(io_err)?.into();
    let args: Array = args.iter().collect();
    f.apply(target, &args).map_err(io_err)?;
    Ok(())
}

struct JsSink(Object);

impl UnpackSink for JsSink {
    fn dir(&mut self, path: &SafePath, _: &Entry) -> io::Result<()> {
        call(&self.0, "dir", &[path.to_string().into()])
    }

    fn file(&mut self, path: &SafePath, entry: &Entry, content: &mut dyn Read) -> io::Result<()> {
        let mtime = entry
            .mtime
            .map(|t| JsValue::from(t as f64 * 1000.0))
            .unwrap_or(JsValue::UNDEFINED);
        call(
            &self.0,
            "begin",
            &[
                path.to_string().into(),
                (entry.file_size() as f64).into(),
                mtime,
            ],
        )?;
        let mut buf = vec![0u8; 1 << 18];
        loop {
            let n = content.read(&mut buf)?;
            if n == 0 {
                break;
            }
            call(&self.0, "write", &[Uint8Array::from(&buf[..n]).into()])?;
        }
        call(&self.0, "end", &[])
    }
}
