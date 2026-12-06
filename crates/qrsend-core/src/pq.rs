//! The post-quantum halves of a device's keys (docs/PROTOCOL.md §9.1,
//! docs/POST-QUANTUM.md). Always beside the older keys (hybrid): whoever
//! would read or forge has to break every scheme at once.
//!
//! Two sets of keys, which grow from the same seeds:
//!
//! - the strongest (since 2026-12): ML-KEM-1024 beside X25519 for the key
//!   exchange; ML-DSA-87 and SLH-DSA-SHA2-256s beside Ed25519 for
//!   signatures. SLH-DSA rests on a hash function alone, neither on lattices
//!   nor on curves: if one of the families falls, the signature still holds.
//! - the earlier ones (0.1.11 to 0.1.18): ML-KEM-768 and ML-DSA-65. A device
//!   is known by them to whoever registered its ID then, and goes on opening
//!   and signing for them.
//!
//! The codes of a transfer are shown on a screen, and a screen can be
//! recorded: what is encrypted today has to hold against a computer of
//! tomorrow. The schemes come from the RustCrypto crates (`ml-kem`, `ml-dsa`,
//! `slh-dsa`); nothing of them is implemented here, only how the shared
//! secrets become one key and how that travels in an age header.

use std::collections::HashSet;

use age_core::format::{FILE_KEY_BYTES, FileKey, Stanza};
use age_core::primitives::{aead_decrypt, aead_encrypt};
use age_core::secrecy::ExposeSecret;
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use ml_dsa::{Keypair, MlDsa65, MlDsa87};
use ml_kem::kem::Decapsulate;
use ml_kem::{EncapsulateDeterministic, EncodedSizeUser, KemCore, MlKem768, MlKem1024};
use sha3::{Digest, Sha3_256};
use slh_dsa::Sha2_256s;
use x25519_dalek::{PublicKey, StaticSecret};

/// Sizes in bytes (FIPS 203, 204, 205) of the earlier keys…
pub const KEM_PUBLIC: usize = 1184;
pub const KEM_CIPHERTEXT: usize = 1088;
pub const SIG_PUBLIC: usize = 1952;
pub const SIGNATURE: usize = crate::manifest::PQ_SIGNATURE;
/// …and of the strongest ones.
pub const KEM_PUBLIC_STRONG: usize = 1568;
pub const KEM_CIPHERTEXT_STRONG: usize = 1568;
pub const SIG_PUBLIC_STRONG: usize = 2592;
pub const SIGNATURE_STRONG: usize = 4627;
pub const SLH_PUBLIC: usize = 64;
pub const SLH_SIGNATURE: usize = 29792;
/// The seeds the keys grow from: the same for both sets (FIPS 203 and 204
/// put the parameters into what they hash a seed with, so the keys of one
/// set tell nothing of the other's).
pub const KEM_SEED: usize = 64;
pub const SIG_SEED: usize = 32;
/// SK.seed, SK.prf and PK.seed of SLH-DSA (FIPS 205 §10.1), 32 bytes each.
pub const SLH_SEED: usize = 96;
/// What a device with the strongest keys signs a meta envelope with beside
/// Ed25519: ML-DSA-65 (for whoever knows its earlier keys), ML-DSA-87 and
/// SLH-DSA, one after the other.
pub const SIGNATURES_STRONG: usize = crate::manifest::PQ_SIGNATURES_STRONG;

/// Which of the two sets of keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// ML-KEM-768, ML-DSA-65 (0.1.11 to 0.1.18).
    Earlier,
    /// ML-KEM-1024, ML-DSA-87, SLH-DSA-SHA2-256s.
    Strongest,
}

/// The tags of the stanzas that wrap a file key for a hybrid recipient:
/// with its earlier keys and with its strongest ones; and, for a recipient
/// that also showed a one-time key (forward secrecy), the same with that
/// key as well (the file key then takes both to open).
pub const STANZA_TAG: &str = "qrsend-pq1";
pub const STANZA_TAG_ONCE: &str = "qrsend-pq2";
pub const STANZA_TAG_STRONG: &str = "qrsend-pq3";
pub const STANZA_TAG_STRONG_ONCE: &str = "qrsend-pq4";
/// What the shared secrets are hashed with into the key that wraps the file
/// key: the combiner of X-Wing, under labels of its own (the keys are not
/// made the way X-Wing makes them, so this is not X-Wing).
const COMBINER_LABEL: &[u8] = b"qrsend-pq1 x25519+mlkem768";
const COMBINER_LABEL_STRONG: &[u8] = b"qrsend-pq3 x25519+mlkem1024";
const COMBINER_LABEL_ONCE: &[u8] = b"qrsend-pq2 x25519+mlkem768, lasting+one-time";
const COMBINER_LABEL_ONCE_STRONG: &[u8] = b"qrsend-pq4 x25519+mlkem1024, lasting+one-time";
/// The context of a post-quantum signature over a meta envelope.
const SIGNATURE_CONTEXT: &[u8] = b"qrsend meta";

impl std::fmt::Debug for PqPublic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let digest = blake3::hash(&self.to_bytes());
        write!(
            f,
            "PqPublic({:?}, {}…)",
            self.level(),
            &digest.to_hex()[..16]
        )
    }
}

/// An ML-KEM encapsulation key of either size. (Boxed: the keys are some
/// kilobytes each.)
#[derive(Clone)]
enum Ek {
    Earlier(Box<<MlKem768 as KemCore>::EncapsulationKey>),
    Strongest(Box<<MlKem1024 as KemCore>::EncapsulationKey>),
}

impl Ek {
    /// None if the size is neither, or the bytes are not a key (FIPS 203
    /// §7.2: its numbers must be reduced; decoding takes every value below
    /// 2^12, and encoding again gives the same bytes only for values below
    /// the modulus).
    fn from_bytes(bytes: &[u8]) -> Option<Ek> {
        let ek = match bytes.len() {
            KEM_PUBLIC => Ek::Earlier(Box::new(EncodedSizeUser::from_bytes(
                &bytes.try_into().ok()?,
            ))),
            KEM_PUBLIC_STRONG => Ek::Strongest(Box::new(EncodedSizeUser::from_bytes(
                &bytes.try_into().ok()?,
            ))),
            _ => return None,
        };
        (ek.to_bytes() == bytes).then_some(ek)
    }

    fn to_bytes(&self) -> Vec<u8> {
        match self {
            Ek::Earlier(k) => k.as_bytes().to_vec(),
            Ek::Strongest(k) => k.as_bytes().to_vec(),
        }
    }

    /// The ciphertext and the shared secret, from 32 random bytes.
    fn encapsulate(&self, random: &[u8]) -> Option<(Vec<u8>, [u8; 32])> {
        let m: [u8; 32] = random.try_into().ok()?;
        match self {
            Ek::Earlier(k) => {
                let (ct, ss) = k.encapsulate_deterministic(&m.into()).ok()?;
                Some((ct.to_vec(), ss.into()))
            }
            Ek::Strongest(k) => {
                let (ct, ss) = k.encapsulate_deterministic(&m.into()).ok()?;
                Some((ct.to_vec(), ss.into()))
            }
        }
    }
}

/// The ML-KEM keys that grow from `seed`, of `level`'s size.
fn kem_keys(seed: &[u8; KEM_SEED], level: Level) -> Ek {
    let (d, z) = seed.split_at(32);
    let (d, z): ([u8; 32], [u8; 32]) = (d.try_into().unwrap(), z.try_into().unwrap());
    match level {
        Level::Earlier => Ek::Earlier(Box::new(
            MlKem768::generate_deterministic(&d.into(), &z.into()).1,
        )),
        Level::Strongest => Ek::Strongest(Box::new(
            MlKem1024::generate_deterministic(&d.into(), &z.into()).1,
        )),
    }
}

/// The shared secret in an ML-KEM ciphertext for the keys of `seed`, of the
/// size that the ciphertext's length says. (ML-KEM never fails to give a
/// secret: for a ciphertext made for another key it gives one that opens
/// nothing.)
fn decapsulate(seed: &[u8; KEM_SEED], ciphertext: &[u8]) -> Option<[u8; 32]> {
    let (d, z) = seed.split_at(32);
    let (d, z): ([u8; 32], [u8; 32]) = (d.try_into().unwrap(), z.try_into().unwrap());
    match ciphertext.len() {
        KEM_CIPHERTEXT => {
            let (dk, _) = MlKem768::generate_deterministic(&d.into(), &z.into());
            let ct = ml_kem::Ciphertext::<MlKem768>::try_from(ciphertext).ok()?;
            dk.decapsulate(&ct).ok().map(Into::into)
        }
        KEM_CIPHERTEXT_STRONG => {
            let (dk, _) = MlKem1024::generate_deterministic(&d.into(), &z.into());
            let ct = ml_kem::Ciphertext::<MlKem1024>::try_from(ciphertext).ok()?;
            dk.decapsulate(&ct).ok().map(Into::into)
        }
        _ => None,
    }
}

/// The public half of a one-time key: an X25519 key and an ML-KEM key made
/// for one transfer and thrown away after it. What was encrypted to them
/// cannot be read any more once they are gone, even by whoever later gets
/// hold of the device's lasting keys. ML-KEM-1024 from versions that have
/// the strongest keys, ML-KEM-768 from those before.
#[derive(Clone, PartialEq, Eq)]
pub struct OncePublic {
    pub x25519: [u8; 32],
    pub kem: Vec<u8>,
}

/// Bytes of a one-time key's public half: with ML-KEM-768, with ML-KEM-1024.
pub const ONCE_PUBLIC: usize = 32 + KEM_PUBLIC;
pub const ONCE_PUBLIC_STRONG: usize = 32 + KEM_PUBLIC_STRONG;
/// Bytes of a one-time key's secret half: the X25519 key and the ML-KEM seed
/// (ML-KEM-768); and, with a 2 in front, of one with ML-KEM-1024.
pub const ONCE_SECRET: usize = 32 + KEM_SEED;

impl OncePublic {
    pub fn to_bytes(&self) -> Vec<u8> {
        [&self.x25519[..], &self.kem[..]].concat()
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<OncePublic> {
        if bytes.len() != ONCE_PUBLIC && bytes.len() != ONCE_PUBLIC_STRONG {
            return None;
        }
        let (x25519, kem) = bytes.split_at(32);
        Ek::from_bytes(kem)?;
        Some(OncePublic {
            x25519: x25519.try_into().unwrap(),
            kem: kem.to_vec(),
        })
    }

    /// What a stanza names the key by.
    pub fn id(&self) -> [u8; 8] {
        blake3::hash(&self.to_bytes()).as_bytes()[..8]
            .try_into()
            .unwrap()
    }

    pub fn level(&self) -> Level {
        match self.kem.len() {
            KEM_PUBLIC => Level::Earlier,
            _ => Level::Strongest,
        }
    }
}

/// The secret half of a one-time key, as the bytes it grows from.
#[derive(Clone)]
pub struct OnceSecret {
    pub x25519: [u8; 32],
    pub kem_seed: [u8; KEM_SEED],
    pub level: Level,
}

impl OnceSecret {
    /// A new one-time key, with ML-KEM-1024.
    pub fn generate() -> Result<OnceSecret, getrandom::Error> {
        let mut secret = OnceSecret {
            x25519: [0; 32],
            kem_seed: [0; KEM_SEED],
            level: Level::Strongest,
        };
        getrandom::getrandom(&mut secret.x25519)?;
        getrandom::getrandom(&mut secret.kem_seed)?;
        Ok(secret)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let keys = [&self.x25519[..], &self.kem_seed[..]].concat();
        match self.level {
            Level::Earlier => keys,
            Level::Strongest => [&[2u8][..], &keys].concat(),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<OnceSecret> {
        let (level, keys) = match bytes.len() {
            ONCE_SECRET => (Level::Earlier, bytes),
            n if n == ONCE_SECRET + 1 && bytes[0] == 2 => (Level::Strongest, &bytes[1..]),
            _ => return None,
        };
        let (x25519, kem_seed) = keys.split_at(32);
        Some(OnceSecret {
            x25519: x25519.try_into().ok()?,
            kem_seed: kem_seed.try_into().ok()?,
            level,
        })
    }

    pub fn public(&self) -> OncePublic {
        OncePublic {
            x25519: PublicKey::from(&StaticSecret::from(self.x25519)).to_bytes(),
            kem: kem_keys(&self.kem_seed, self.level).to_bytes(),
        }
    }
}

/// The post-quantum public keys of a device.
#[derive(Clone, PartialEq, Eq)]
pub struct PqPublic {
    /// ML-KEM encapsulation key: ML-KEM-1024 ([`KEM_PUBLIC_STRONG`] bytes)
    /// among the strongest keys, ML-KEM-768 ([`KEM_PUBLIC`]) among the
    /// earlier ones.
    pub kem: Vec<u8>,
    /// ML-DSA verifying key: ML-DSA-87 ([`SIG_PUBLIC_STRONG`]) or ML-DSA-65
    /// ([`SIG_PUBLIC`]).
    pub sig: Vec<u8>,
    /// The SLH-DSA-SHA2-256s verifying key ([`SLH_PUBLIC`] bytes), among the
    /// strongest keys only.
    pub slh: Option<Vec<u8>>,
}

impl PqPublic {
    pub fn level(&self) -> Level {
        match self.slh {
            Some(_) => Level::Strongest,
            None => Level::Earlier,
        }
    }

    /// From the keys one after the other (ML-KEM, ML-DSA, and SLH-DSA among
    /// the strongest); none if the sizes are of neither set or the
    /// encapsulation key is not one.
    pub fn from_bytes(bytes: &[u8]) -> Option<PqPublic> {
        let (kem, sig, slh) = match bytes.len() {
            n if n == KEM_PUBLIC + SIG_PUBLIC => {
                let (kem, sig) = bytes.split_at(KEM_PUBLIC);
                (kem, sig, None)
            }
            n if n == KEM_PUBLIC_STRONG + SIG_PUBLIC_STRONG + SLH_PUBLIC => {
                let (kem, rest) = bytes.split_at(KEM_PUBLIC_STRONG);
                let (sig, slh) = rest.split_at(SIG_PUBLIC_STRONG);
                slh_dsa::VerifyingKey::<Sha2_256s>::try_from(slh).ok()?;
                (kem, sig, Some(slh.to_vec()))
            }
            _ => return None,
        };
        Ek::from_bytes(kem)?;
        Some(PqPublic {
            kem: kem.to_vec(),
            sig: sig.to_vec(),
            slh,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        [
            self.kem.as_slice(),
            self.sig.as_slice(),
            self.slh.as_deref().unwrap_or_default(),
        ]
        .concat()
    }

    /// Whether `signatures` are this device's post-quantum signatures over
    /// `message`, every one its keys call for: ML-DSA-65 ([`SIGNATURE`]
    /// bytes) of the earlier keys; ML-DSA-87 and SLH-DSA of the strongest,
    /// which come after an ML-DSA-65 signature ([`SIGNATURES_STRONG`] bytes
    /// in all; that one is for whoever knows the earlier keys, and is not
    /// looked at here).
    pub fn verify(&self, message: &[u8], signatures: &[u8]) -> bool {
        match &self.slh {
            None => {
                signatures.len() >= SIGNATURE
                    && verify_mldsa::<MlDsa65>(&self.sig, message, &signatures[..SIGNATURE])
            }
            Some(slh) => {
                if signatures.len() != SIGNATURES_STRONG {
                    return false;
                }
                let (mldsa, slh_signature) = signatures[SIGNATURE..].split_at(SIGNATURE_STRONG);
                verify_mldsa::<MlDsa87>(&self.sig, message, mldsa)
                    && verify_slh(slh, message, slh_signature)
            }
        }
    }
}

fn verify_mldsa<P: ml_dsa::MlDsaParams>(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let (Ok(key), Ok(signature)) = (
        ml_dsa::EncodedVerifyingKey::<P>::try_from(key),
        ml_dsa::EncodedSignature::<P>::try_from(signature),
    ) else {
        return false;
    };
    let key = ml_dsa::VerifyingKey::<P>::decode(&key);
    ml_dsa::Signature::<P>::decode(&signature)
        .is_some_and(|s| key.verify_with_context(message, SIGNATURE_CONTEXT, &s))
}

fn verify_slh(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let (Ok(key), Ok(signature)) = (
        slh_dsa::VerifyingKey::<Sha2_256s>::try_from(key),
        slh_dsa::Signature::<Sha2_256s>::try_from(signature),
    ) else {
        return false;
    };
    key.try_verify_with_context(message, SIGNATURE_CONTEXT, &signature)
        .is_ok()
}

/// The post-quantum secret keys of a device, as the seeds they grow from.
/// Without the SLH-DSA seed (an identity from 0.1.11 to 0.1.18, until it is
/// [given one](crate::crypto::DeviceIdentity::upgrade)), the device has the
/// earlier keys only.
#[derive(Clone)]
pub struct PqSecret {
    pub kem_seed: [u8; KEM_SEED],
    pub sig_seed: [u8; SIG_SEED],
    pub slh_seed: Option<[u8; SLH_SEED]>,
}

impl PqSecret {
    /// New keys: the strongest.
    pub fn generate() -> Result<PqSecret, getrandom::Error> {
        let mut secret = PqSecret {
            kem_seed: [0; KEM_SEED],
            sig_seed: [0; SIG_SEED],
            slh_seed: None,
        };
        getrandom::getrandom(&mut secret.kem_seed)?;
        getrandom::getrandom(&mut secret.sig_seed)?;
        secret.strengthen()?;
        Ok(secret)
    }

    /// Gives keys of the earlier set the strongest ones: the seeds it has
    /// stay (and with them its earlier keys), an SLH-DSA seed is added.
    /// False: it had them.
    pub fn strengthen(&mut self) -> Result<bool, getrandom::Error> {
        if self.slh_seed.is_some() {
            return Ok(false);
        }
        let mut seed = [0u8; SLH_SEED];
        getrandom::getrandom(&mut seed)?;
        self.slh_seed = Some(seed);
        Ok(true)
    }

    pub fn level(&self) -> Level {
        match self.slh_seed {
            Some(_) => Level::Strongest,
            None => Level::Earlier,
        }
    }

    fn slh(&self) -> Option<slh_dsa::SigningKey<Sha2_256s>> {
        let seed = self.slh_seed.as_ref()?;
        Some(slh_dsa::SigningKey::<Sha2_256s>::slh_keygen_internal(
            &seed[..32],
            &seed[32..64],
            &seed[64..],
        ))
    }

    /// The public keys: the strongest, if it has them.
    pub fn public(&self) -> PqPublic {
        match self.slh() {
            Some(slh) => PqPublic {
                kem: kem_keys(&self.kem_seed, Level::Strongest).to_bytes(),
                sig: ml_dsa::SigningKey::<MlDsa87>::from_seed(&self.sig_seed.into())
                    .verifying_key()
                    .encode()
                    .to_vec(),
                slh: Some(slh.verifying_key().to_bytes().to_vec()),
            },
            None => self.earlier_public(),
        }
    }

    /// The earlier public keys: what versions from 0.1.11 to 0.1.18 know a
    /// device by.
    pub fn earlier_public(&self) -> PqPublic {
        PqPublic {
            kem: kem_keys(&self.kem_seed, Level::Earlier).to_bytes(),
            sig: ml_dsa::SigningKey::<MlDsa65>::from_seed(&self.sig_seed.into())
                .verifying_key()
                .encode()
                .to_vec(),
            slh: None,
        }
    }

    /// The post-quantum signatures over `message`: ML-DSA-65 alone with the
    /// earlier keys ([`SIGNATURE`] bytes); with the strongest, ML-DSA-65,
    /// ML-DSA-87 and SLH-DSA ([`SIGNATURES_STRONG`] bytes), so that whoever
    /// knows either set of the device's keys can check it with every key it
    /// knows. Deterministic: the same message gives the same signatures, and
    /// no randomness is needed to sign.
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        fn mldsa<P: ml_dsa::MlDsaParams>(seed: &[u8; SIG_SEED], message: &[u8]) -> Vec<u8> {
            ml_dsa::SigningKey::<P>::from_seed(&(*seed).into())
                .expanded_key()
                .sign_deterministic(message, SIGNATURE_CONTEXT)
                .expect("the context is short")
                .encode()
                .to_vec()
        }
        let mut out = mldsa::<MlDsa65>(&self.sig_seed, message);
        if let Some(slh) = self.slh() {
            out.extend_from_slice(&mldsa::<MlDsa87>(&self.sig_seed, message));
            out.extend_from_slice(
                &slh.try_sign_with_context(message, SIGNATURE_CONTEXT, None)
                    .expect("the context is short")
                    .to_bytes(),
            );
        }
        out
    }
}

/// The key that wraps a file key: both shared secrets, and what ties the
/// X25519 one to this exchange (ML-KEM's secret is tied to its ciphertext
/// and key by itself).
fn wrap_key(
    label: &[u8],
    ss_kem: &[u8],
    ss_x: &[u8; 32],
    ephemeral: &[u8; 32],
    recipient: &[u8; 32],
) -> [u8; 32] {
    let mut h = Sha3_256::new();
    h.update(ss_kem);
    h.update(ss_x);
    h.update(ephemeral);
    h.update(recipient);
    h.update(label);
    h.finalize().into()
}

/// A device that is encrypted to with both schemes.
pub struct HybridRecipient {
    x25519: [u8; 32],
    kem: Ek,
    /// The one-time key it showed for this transfer, if it did.
    once: Option<(OncePublic, Ek)>,
}

impl HybridRecipient {
    /// `x25519`: the device's X25519 public key; `pq`: its other keys (the
    /// strongest it is known by are used).
    pub fn new(x25519: [u8; 32], pq: &PqPublic) -> Option<HybridRecipient> {
        Some(HybridRecipient {
            x25519,
            kem: Ek::from_bytes(&pq.kem)?,
            once: None,
        })
    }

    /// With forward secrecy: the file key takes the one-time key as well.
    pub fn with_once(mut self, once: &OncePublic) -> Option<HybridRecipient> {
        self.once = Some((once.clone(), Ek::from_bytes(&once.kem)?));
        Some(self)
    }
}

impl age::Recipient for HybridRecipient {
    fn wrap_file_key(
        &self,
        file_key: &FileKey,
    ) -> Result<(Vec<Stanza>, HashSet<String>), age::EncryptError> {
        let failed = |what: &str| age::EncryptError::Io(std::io::Error::other(what.to_string()));
        let mut random = [0u8; 96];
        getrandom::getrandom(&mut random).map_err(|_| failed("no randomness"))?;
        let ephemeral = StaticSecret::from(<[u8; 32]>::try_from(&random[..32]).unwrap());
        let ephemeral_public = PublicKey::from(&ephemeral).to_bytes();
        // (A key that is no point of the curve at all gives nothing to
        // agree on.)
        let agree = |with: &[u8; 32]| {
            let shared = ephemeral.diffie_hellman(&PublicKey::from(*with));
            shared
                .was_contributory()
                .then(|| shared.to_bytes())
                .ok_or_else(|| failed("the recipient's X25519 key is not usable"))
        };
        let ss_x = agree(&self.x25519)?;
        let (mut body, ss_kem) = self
            .kem
            .encapsulate(&random[32..64])
            .ok_or_else(|| failed("ML-KEM"))?;
        let strong = matches!(self.kem, Ek::Strongest(_));
        let lasting = wrap_key(
            if strong {
                COMBINER_LABEL_STRONG
            } else {
                COMBINER_LABEL
            },
            &ss_kem,
            &ss_x,
            &ephemeral_public,
            &self.x25519,
        );
        let (tag, args, key) = match &self.once {
            None => (
                if strong {
                    STANZA_TAG_STRONG
                } else {
                    STANZA_TAG
                },
                vec![STANDARD_NO_PAD.encode(ephemeral_public)],
                lasting,
            ),
            Some((once, once_kem)) => {
                let once_x = agree(&once.x25519)?;
                let (once_ciphertext, once_ss) = once_kem
                    .encapsulate(&random[64..])
                    .ok_or_else(|| failed("ML-KEM"))?;
                body.extend_from_slice(&once_ciphertext);
                (
                    if strong {
                        STANZA_TAG_STRONG_ONCE
                    } else {
                        STANZA_TAG_ONCE
                    },
                    vec![
                        STANDARD_NO_PAD.encode(ephemeral_public),
                        STANDARD_NO_PAD.encode(once.id()),
                    ],
                    wrap_key_once(&lasting, &once_ss, &once_x, &once.x25519, once.level()),
                )
            }
        };
        body.extend_from_slice(&aead_encrypt(&key, file_key.expose_secret()));
        Ok((
            vec![Stanza {
                tag: tag.to_owned(),
                args,
                body,
            }],
            HashSet::new(),
        ))
    }
}

/// The key that wraps a file key for a recipient with a one-time key: the
/// key for its lasting keys (see `wrap_key`), and what was agreed with the
/// one-time ones. Whoever lacks either cannot make it.
fn wrap_key_once(
    lasting: &[u8; 32],
    ss_kem: &[u8],
    ss_x: &[u8; 32],
    once_x: &[u8; 32],
    once: Level,
) -> [u8; 32] {
    let mut h = Sha3_256::new();
    h.update(lasting);
    h.update(ss_kem);
    h.update(ss_x);
    h.update(once_x);
    h.update(match once {
        Level::Earlier => COMBINER_LABEL_ONCE,
        Level::Strongest => COMBINER_LABEL_ONCE_STRONG,
    });
    h.finalize().into()
}

/// What a stanza of ours is: the size of its lasting ciphertext, and of its
/// one-time one (0 without).
fn shape(stanza: &Stanza) -> Option<(usize, usize)> {
    let (lasting, once) = match (stanza.tag.as_str(), stanza.args.len()) {
        (STANZA_TAG, 1) => (KEM_CIPHERTEXT, false),
        (STANZA_TAG_ONCE, 2) => (KEM_CIPHERTEXT, true),
        (STANZA_TAG_STRONG, 1) => (KEM_CIPHERTEXT_STRONG, false),
        (STANZA_TAG_STRONG_ONCE, 2) => (KEM_CIPHERTEXT_STRONG, true),
        _ => return None,
    };
    let rest = stanza
        .body
        .len()
        .checked_sub(lasting + FILE_KEY_BYTES + 16)?;
    match (once, rest) {
        (false, 0) => Some((lasting, 0)),
        (true, KEM_CIPHERTEXT | KEM_CIPHERTEXT_STRONG) => Some((lasting, rest)),
        _ => None,
    }
}

/// The one-time key a stanza was made for (its name), if it is of that kind.
pub fn stanza_once(stanza: &Stanza) -> Option<[u8; 8]> {
    if shape(stanza)?.1 == 0 {
        return None;
    }
    STANDARD_NO_PAD
        .decode(&stanza.args[1])
        .ok()?
        .try_into()
        .ok()
}

/// Which of a device's keys a hybrid stanza was made for, if it is one.
pub fn stanza_level(stanza: &Stanza) -> Option<Level> {
    Some(match shape(stanza)?.0 {
        KEM_CIPHERTEXT => Level::Earlier,
        _ => Level::Strongest,
    })
}

/// Of a stanza made for a one-time key as well: which size that key is.
pub fn stanza_once_level(stanza: &Stanza) -> Option<Level> {
    match shape(stanza)?.1 {
        0 => None,
        KEM_CIPHERTEXT => Some(Level::Earlier),
        _ => Some(Level::Strongest),
    }
}

/// The ephemeral X25519 key of a hybrid stanza, if `stanza` is one.
pub fn stanza_ephemeral(stanza: &Stanza) -> Option<[u8; 32]> {
    shape(stanza)?;
    STANDARD_NO_PAD
        .decode(&stanza.args[0])
        .ok()?
        .try_into()
        .ok()
}

/// Opens a hybrid stanza. `ss_x`: the X25519 secret shared with the
/// stanza's ephemeral key, computed by whoever holds this device's X25519
/// secret (which may be a key store that never gives it out); `recipient`:
/// this device's X25519 public key. None: the stanza is of another kind, or
/// was made for another device (a file for several devices holds one for
/// each), or was changed on the way.
pub fn open_stanza(
    stanza: &Stanza,
    ss_x: &[u8; 32],
    recipient: &[u8; 32],
    secret: &PqSecret,
    once: &[OnceSecret],
) -> Option<FileKey> {
    let (lasting, once_size) = shape(stanza)?;
    let ephemeral = stanza_ephemeral(stanza)?;
    let (ciphertext, rest) = stanza.body.split_at(lasting);
    let ss_kem = decapsulate(&secret.kem_seed, ciphertext)?;
    let label = match lasting {
        KEM_CIPHERTEXT => COMBINER_LABEL,
        _ => COMBINER_LABEL_STRONG,
    };
    let mut key = wrap_key(label, &ss_kem, ss_x, &ephemeral, recipient);
    let mut wrapped = rest;
    // Made for a one-time key as well: one of those held here, or none.
    if let Some(id) = stanza_once(stanza) {
        let once = once.iter().find(|o| o.public().id() == id)?;
        let (ciphertext, rest) = rest.split_at(once_size);
        let expected = match once.level {
            Level::Earlier => KEM_CIPHERTEXT,
            Level::Strongest => KEM_CIPHERTEXT_STRONG,
        };
        if once_size != expected {
            return None;
        }
        let once_ss = decapsulate(&once.kem_seed, ciphertext)?;
        let once_x = StaticSecret::from(once.x25519).diffie_hellman(&PublicKey::from(ephemeral));
        key = wrap_key_once(
            &key,
            &once_ss,
            once_x.as_bytes(),
            &once.public().x25519,
            once.level,
        );
        wrapped = rest;
    }
    let opened = aead_decrypt(&key, FILE_KEY_BYTES, wrapped).ok()?;
    Some(FileKey::init_with_mut(|key| key.copy_from_slice(&opened)))
}

/// The keys that open hybrid stanzas, on a device that holds its X25519
/// secret itself.
pub struct HybridIdentity {
    x25519: StaticSecret,
    secret: PqSecret,
    /// The one-time keys shown and not yet done with.
    pub once: Vec<OnceSecret>,
}

impl HybridIdentity {
    pub fn new(x25519_secret: [u8; 32], secret: PqSecret) -> HybridIdentity {
        HybridIdentity {
            x25519: StaticSecret::from(x25519_secret),
            secret,
            once: Vec::new(),
        }
    }
}

impl age::Identity for HybridIdentity {
    fn unwrap_stanza(&self, stanza: &Stanza) -> Option<Result<FileKey, age::DecryptError>> {
        let ephemeral = stanza_ephemeral(stanza)?;
        let ss_x = self.x25519.diffie_hellman(&PublicKey::from(ephemeral));
        let recipient = PublicKey::from(&self.x25519).to_bytes();
        open_stanza(
            stanza,
            ss_x.as_bytes(),
            &recipient,
            &self.secret,
            &self.once,
        )
        .map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::{Identity, Recipient};

    fn device() -> ([u8; 32], [u8; 32], PqSecret) {
        let mut x = [0u8; 32];
        getrandom::getrandom(&mut x).unwrap();
        let public = PublicKey::from(&StaticSecret::from(x)).to_bytes();
        (x, public, PqSecret::generate().unwrap())
    }

    /// A device with the earlier keys only (as from 0.1.11 to 0.1.18).
    fn earlier(secret: &PqSecret) -> PqSecret {
        PqSecret {
            slh_seed: None,
            ..secret.clone()
        }
    }

    fn copy(stanza: &Stanza) -> Stanza {
        Stanza {
            tag: stanza.tag.clone(),
            args: stanza.args.clone(),
            body: stanza.body.clone(),
        }
    }

    fn file_key() -> FileKey {
        FileKey::init_with_mut(|k| getrandom::getrandom(k).unwrap())
    }

    #[test]
    fn sizes_are_those_of_the_standards() {
        let secret = PqSecret::generate().unwrap();
        assert_eq!(secret.level(), Level::Strongest);
        let public = secret.public();
        assert_eq!(
            (
                public.kem.len(),
                public.sig.len(),
                public.slh.as_ref().map(Vec::len)
            ),
            (KEM_PUBLIC_STRONG, SIG_PUBLIC_STRONG, Some(SLH_PUBLIC))
        );
        assert_eq!(public.level(), Level::Strongest);
        assert_eq!(secret.sign(b"x").len(), SIGNATURES_STRONG);
        assert_eq!(
            SIGNATURES_STRONG,
            SIGNATURE + SIGNATURE_STRONG + SLH_SIGNATURE
        );
        assert_eq!(PqPublic::from_bytes(&public.to_bytes()), Some(public));

        let older = earlier(&secret);
        let public = older.public();
        assert_eq!(public, secret.earlier_public());
        assert_eq!(
            (public.kem.len(), public.sig.len(), public.level()),
            (KEM_PUBLIC, SIG_PUBLIC, Level::Earlier)
        );
        assert_eq!(older.sign(b"x").len(), SIGNATURE);
        assert_eq!(PqPublic::from_bytes(&public.to_bytes()), Some(public));
    }

    /// The earlier keys grow from the same seeds as the strongest: given
    /// the strongest, a device keeps the earlier ones it was known by.
    #[test]
    fn strengthening_keeps_the_earlier_keys() {
        let mut secret = earlier(&PqSecret::generate().unwrap());
        let before = secret.public();
        assert!(secret.strengthen().unwrap());
        assert!(!secret.strengthen().unwrap());
        assert_eq!(secret.earlier_public(), before);
        assert_ne!(secret.public(), before);
        // Each set's signatures hold for its keys, and the strongest sign
        // with the earlier key too (for whoever knows only that).
        let signatures = secret.sign(b"m");
        assert!(before.verify(b"m", &signatures));
        assert!(secret.public().verify(b"m", &signatures));
        assert!(before.verify(b"m", &earlier(&secret).sign(b"m")));
        // The strongest keys take nothing less than all of their signatures.
        assert!(!secret.public().verify(b"m", &earlier(&secret).sign(b"m")));
    }

    #[test]
    fn a_file_key_wrapped_for_a_device_is_opened_by_it_alone() {
        let (x, x_public, secret) = device();
        let key = file_key();
        let to = HybridRecipient::new(x_public, &secret.public()).unwrap();
        let (stanzas, labels) = to.wrap_file_key(&key).unwrap();
        assert!(labels.is_empty() && stanzas.len() == 1);
        assert_eq!(stanzas[0].tag, STANZA_TAG_STRONG);
        assert_eq!(stanzas[0].body.len(), KEM_CIPHERTEXT_STRONG + 32);
        assert_eq!(stanza_level(&stanzas[0]), Some(Level::Strongest));

        let own = HybridIdentity::new(x, secret.clone());
        let opened = own.unwrap_stanza(&stanzas[0]).unwrap().unwrap();
        assert_eq!(opened.expose_secret(), key.expose_secret());

        // Either half alone is not enough: the right lattice key with
        // another X25519 key, and the other way round.
        let (other_x, _, other_secret) = device();
        for wrong in [
            HybridIdentity::new(other_x, secret.clone()),
            HybridIdentity::new(x, other_secret),
        ] {
            assert!(wrong.unwrap_stanza(&stanzas[0]).is_none());
        }
        // Changed on the way, anywhere: not opened.
        for at in [
            0,
            500,
            KEM_CIPHERTEXT_STRONG - 1,
            KEM_CIPHERTEXT_STRONG,
            KEM_CIPHERTEXT_STRONG + 31,
        ] {
            let mut damaged = copy(&stanzas[0]);
            damaged.body[at] ^= 1;
            assert!(own.unwrap_stanza(&damaged).is_none(), "{at}");
        }
        let mut damaged = copy(&stanzas[0]);
        damaged.args[0] = STANDARD_NO_PAD.encode([7u8; 32]);
        assert!(own.unwrap_stanza(&damaged).is_none());
        // Another kind of stanza, or one of the wrong shape, is not ours.
        let mut other = copy(&stanzas[0]);
        other.tag = "X25519".into();
        assert!(own.unwrap_stanza(&other).is_none());
        let mut short = copy(&stanzas[0]);
        short.body.pop();
        assert!(own.unwrap_stanza(&short).is_none());
        // A stanza of one kind under the other's tag: not opened.
        let mut relabeled = copy(&stanzas[0]);
        relabeled.tag = STANZA_TAG.into();
        assert!(own.unwrap_stanza(&relabeled).is_none());
    }

    /// Whoever registered the device's ID before it had the strongest keys
    /// encrypts to the earlier ones, as before; the device opens that, with
    /// the same seeds.
    #[test]
    fn what_was_wrapped_for_the_earlier_keys_is_opened_as_before() {
        let (x, x_public, secret) = device();
        let key = file_key();
        let to = HybridRecipient::new(x_public, &secret.earlier_public()).unwrap();
        let stanza = to.wrap_file_key(&key).unwrap().0.remove(0);
        assert_eq!(stanza.tag, STANZA_TAG);
        assert_eq!(stanza.body.len(), KEM_CIPHERTEXT + 32);
        assert_eq!(stanza_level(&stanza), Some(Level::Earlier));
        for own in [
            HybridIdentity::new(x, secret.clone()),
            HybridIdentity::new(x, earlier(&secret)),
        ] {
            let opened = own.unwrap_stanza(&stanza).unwrap().unwrap();
            assert_eq!(opened.expose_secret(), key.expose_secret());
        }
        let mut relabeled = copy(&stanza);
        relabeled.tag = STANZA_TAG_STRONG.into();
        assert!(
            HybridIdentity::new(x, secret)
                .unwrap_stanza(&relabeled)
                .is_none()
        );
    }

    /// Forward secrecy: with a one-time key, the file key takes the lasting
    /// keys and the one-time ones; once those are gone, nothing opens it.
    #[test]
    fn a_one_time_key_is_needed_beside_the_lasting_ones_and_then_gone() {
        let (x, x_public, secret) = device();
        let once = OnceSecret::generate().unwrap();
        let shown = once.public();
        assert_eq!(shown.to_bytes().len(), ONCE_PUBLIC_STRONG);
        assert_eq!(shown.level(), Level::Strongest);
        assert_eq!(
            OncePublic::from_bytes(&shown.to_bytes()).unwrap().id(),
            shown.id()
        );
        assert_eq!(
            OnceSecret::from_bytes(&once.to_bytes())
                .unwrap()
                .public()
                .id(),
            shown.id()
        );
        let key = file_key();
        let to = HybridRecipient::new(x_public, &secret.public())
            .unwrap()
            .with_once(&shown)
            .unwrap();
        let stanza = to.wrap_file_key(&key).unwrap().0.remove(0);
        assert_eq!(stanza.tag, STANZA_TAG_STRONG_ONCE);
        assert_eq!(stanza.body.len(), 2 * KEM_CIPHERTEXT_STRONG + 32);
        assert_eq!(stanza_once(&stanza), Some(shown.id()));
        assert_eq!(stanza_once_level(&stanza), Some(Level::Strongest));

        let mut own = HybridIdentity::new(x, secret.clone());
        // The lasting keys alone (all that is left afterwards): nothing.
        assert!(own.unwrap_stanza(&stanza).is_none());
        // Another one-time key: nothing.
        own.once.push(OnceSecret::generate().unwrap());
        assert!(own.unwrap_stanza(&stanza).is_none());
        // The one it was made for: the file key.
        own.once.push(once.clone());
        let opened = own.unwrap_stanza(&stanza).unwrap().unwrap();
        assert_eq!(opened.expose_secret(), key.expose_secret());
        // The one-time key with another device's lasting keys: nothing
        // (whoever copied the key off the screen gains nothing by it).
        let (other_x, _, other_secret) = device();
        let mut thief = HybridIdentity::new(other_x, other_secret);
        thief.once.push(once);
        assert!(thief.unwrap_stanza(&stanza).is_none());
        // Changed anywhere: not opened.
        for at in [0, KEM_CIPHERTEXT_STRONG, 2 * KEM_CIPHERTEXT_STRONG + 5] {
            let mut damaged = copy(&stanza);
            damaged.body[at] ^= 1;
            assert!(own.unwrap_stanza(&damaged).is_none(), "{at}");
        }
    }

    /// Every pairing of lasting and one-time keys of either size: what a
    /// sender that knows a device's earlier ID makes with a one-time key
    /// from a newer version, and the other way round.
    #[test]
    fn one_time_keys_of_either_size_go_with_lasting_keys_of_either() {
        let (x, x_public, secret) = device();
        for (lasting, tag) in [
            (secret.earlier_public(), STANZA_TAG_ONCE),
            (secret.public(), STANZA_TAG_STRONG_ONCE),
        ] {
            for level in [Level::Earlier, Level::Strongest] {
                let once = OnceSecret {
                    level,
                    ..OnceSecret::generate().unwrap()
                };
                let restored = OnceSecret::from_bytes(&once.to_bytes()).unwrap();
                assert!(restored.public() == once.public());
                assert_eq!(once.public().level(), level);
                let key = file_key();
                let stanza = HybridRecipient::new(x_public, &lasting)
                    .unwrap()
                    .with_once(&once.public())
                    .unwrap()
                    .wrap_file_key(&key)
                    .unwrap()
                    .0
                    .remove(0);
                assert_eq!(stanza.tag, tag);
                assert_eq!(stanza_once_level(&stanza), Some(level));
                let mut own = HybridIdentity::new(x, secret.clone());
                assert!(own.unwrap_stanza(&stanza).is_none());
                // The same key taken for the other size opens nothing.
                own.once.push(OnceSecret {
                    level: match level {
                        Level::Earlier => Level::Strongest,
                        Level::Strongest => Level::Earlier,
                    },
                    ..once.clone()
                });
                assert!(own.unwrap_stanza(&stanza).is_none());
                own.once.push(once);
                let opened = own.unwrap_stanza(&stanza).unwrap().unwrap();
                assert_eq!(opened.expose_secret(), key.expose_secret());
            }
        }
    }

    #[test]
    fn two_wrappings_of_one_key_share_nothing() {
        let (_, x_public, secret) = device();
        let key = file_key();
        let to = HybridRecipient::new(x_public, &secret.public()).unwrap();
        let (a, b) = (
            to.wrap_file_key(&key).unwrap().0,
            to.wrap_file_key(&key).unwrap().0,
        );
        assert_ne!(a[0].args, b[0].args);
        assert_ne!(a[0].body, b[0].body);
    }

    #[test]
    fn signatures_hold_for_the_message_and_the_key_only() {
        let secret = PqSecret::generate().unwrap();
        let public = secret.public();
        let signature = secret.sign(b"the message");
        assert!(public.verify(b"the message", &signature));
        assert!(!public.verify(b"the massage", &signature));
        assert!(
            !PqSecret::generate()
                .unwrap()
                .public()
                .verify(b"the message", &signature)
        );
        // Either of the two of the strongest keys changed: not taken. (The
        // ML-DSA-65 one in front is for whoever knows the earlier keys.)
        for at in [SIGNATURE + 100, SIGNATURE + SIGNATURE_STRONG + 100] {
            let mut damaged = signature.clone();
            damaged[at] ^= 1;
            assert!(!public.verify(b"the message", &damaged), "{at}");
        }
        assert!(!public.verify(b"the message", &signature[..SIGNATURES_STRONG - 1]));
        assert!(!public.verify(b"the message", &signature[..SIGNATURE]));
        assert!(!public.verify(b"the message", &[]));
        // The earlier keys check the first signature, and only that.
        let older = secret.earlier_public();
        assert!(older.verify(b"the message", &signature));
        let mut damaged = signature.clone();
        damaged[100] ^= 1;
        assert!(!older.verify(b"the message", &damaged));
        assert!(!older.verify(b"the message", &signature[..SIGNATURE - 1]));
    }

    /// The keys follow from the seeds alone: what is stored is the seeds.
    #[test]
    fn the_same_seeds_are_the_same_keys() {
        let secret = PqSecret {
            kem_seed: [3; KEM_SEED],
            sig_seed: [4; SIG_SEED],
            slh_seed: None,
        };
        assert_eq!(secret.public(), secret.clone().public());
        assert_eq!(secret.sign(b"m"), secret.sign(b"m"));
        // Fixed for good: a change here would lock every device out of
        // what was encrypted to it before.
        let digest = blake3::hash(&secret.public().to_bytes());
        assert_eq!(
            digest.to_hex().as_str(),
            "f272cbcd4ad66befced50affeb01062ba45abb59deb43020831f7b5072fe795a",
        );
        let strong = PqSecret {
            slh_seed: Some([5; SLH_SEED]),
            ..secret.clone()
        };
        assert_eq!(strong.earlier_public(), secret.public());
        assert_eq!(strong.sign(b"m"), strong.sign(b"m"));
        let digest = blake3::hash(&strong.public().to_bytes());
        assert_eq!(
            digest.to_hex().as_str(),
            "124700a36b0edbbf73ea2c9d9550b4c260094a183a3c3eaeed4032181606ca6b",
        );
    }

    /// Public keys come from others (a code, a file): anything may be in them.
    #[test]
    fn keys_that_are_not_keys_are_refused() {
        let public = PqSecret::generate().unwrap().public();
        let bytes = public.to_bytes();
        assert!(PqPublic::from_bytes(&bytes[..bytes.len() - 1]).is_none());
        assert!(PqPublic::from_bytes(&[]).is_none());
        // Numbers not reduced (all bits set): no encapsulation key.
        let mut bad = bytes.clone();
        bad[..2].fill(0xff);
        assert!(PqPublic::from_bytes(&bad).is_none());
        // A verifying key of nonsense verifies nothing, and nothing panics.
        let nonsense = PqPublic {
            kem: public.kem.clone(),
            sig: vec![0xff; SIG_PUBLIC_STRONG],
            slh: Some(vec![0xff; SLH_PUBLIC]),
        };
        assert!(!nonsense.verify(b"m", &vec![0u8; SIGNATURES_STRONG]));
        let nonsense = PqPublic {
            kem: vec![0; KEM_PUBLIC],
            sig: vec![0xff; SIG_PUBLIC],
            slh: None,
        };
        assert!(!nonsense.verify(b"m", &vec![0u8; SIGNATURE]));
        // The keys of one set with the sizes of the other: neither.
        let older = PqSecret::generate().unwrap().earlier_public();
        let mixed = [&public.kem[..], &older.sig[..]].concat();
        assert!(PqPublic::from_bytes(&mixed).is_none());
    }
}
