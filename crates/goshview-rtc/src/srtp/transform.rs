//! Session key derivation, AES-CM encryption and HMAC-SHA1-80 tags.

use aes::Aes128;
use ctr::CtrCore;
use ctr::cipher::{InnerIvInit, KeyInit, StreamCipher, StreamCipherCoreWrapper};
use ctr::flavors::Ctr128BE;

use super::MASTER_KEY_SALT_LEN;
use crate::crypto::HmacSha1Key;

pub(super) const TAG_LEN: usize = 10;
const KEY_LEN: usize = 16;
const SALT_LEN: usize = 14;
const AUTH_KEY_LEN: usize = 20;

/// RFC 3711 §4.3.2 labels. Each is the encryption key label; the
/// authentication key and salt labels follow it.
const RTP_LABELS: u8 = 0x00;
const RTCP_LABELS: u8 = 0x03;

/// The session keys for one packet type in one direction.
pub(super) struct Transform {
    aes: Aes128,
    salt: [u8; SALT_LEN],
    auth: HmacSha1Key,
}

/// The RTP and RTCP transforms of a master key and salt.
pub(super) fn derive_transforms(
    master_key_salt: &[u8; MASTER_KEY_SALT_LEN],
) -> (Transform, Transform) {
    let (key, salt) = master_key_salt.split_at(KEY_LEN);
    let master = Aes128::new_from_slice(key).expect("the key is 16 bytes");
    (
        Transform::derive(&master, salt, RTP_LABELS),
        Transform::derive(&master, salt, RTCP_LABELS),
    )
}

impl Transform {
    fn derive(master: &Aes128, master_salt: &[u8], labels: u8) -> Self {
        let key: [u8; KEY_LEN] = derive_key(master, master_salt, labels);
        let auth: [u8; AUTH_KEY_LEN] = derive_key(master, master_salt, labels + 1);
        Self {
            aes: Aes128::new(&key.into()),
            auth: HmacSha1Key::new(&auth),
            salt: derive_key(master, master_salt, labels + 2),
        }
    }

    /// Encrypts or decrypts `data` as packet `index` of `ssrc` (RFC 3711 §4.1.1).
    pub(super) fn crypt(&self, ssrc: u32, index: u64, data: &mut [u8]) {
        let mut iv = [0u8; 16];
        iv[..SALT_LEN].copy_from_slice(&self.salt);
        for (byte, x) in iv[4..8].iter_mut().zip(ssrc.to_be_bytes()) {
            *byte ^= x;
        }
        for (byte, x) in iv[8..14].iter_mut().zip(&index.to_be_bytes()[2..]) {
            *byte ^= x;
        }
        aes_ctr(&self.aes, iv, data);
    }

    /// The truncated MAC of the concatenation of `parts`.
    pub(super) fn tag(&self, parts: &[&[u8]]) -> [u8; TAG_LEN] {
        let mac = self.auth.mac(parts);
        let mut tag = [0; TAG_LEN];
        tag.copy_from_slice(&mac[..TAG_LEN]);
        tag
    }
}

/// The RFC 3711 §4.3.1 key derivation with a key derivation rate of zero.
fn derive_key<const N: usize>(master: &Aes128, master_salt: &[u8], label: u8) -> [u8; N] {
    let mut iv = [0u8; 16];
    iv[..SALT_LEN].copy_from_slice(master_salt);
    iv[7] ^= label;
    let mut key = [0; N];
    aes_ctr(master, iv, &mut key);
    key
}

fn aes_ctr(aes: &Aes128, iv: [u8; 16], data: &mut [u8]) {
    let core = CtrCore::<&Aes128, Ctr128BE>::inner_iv_init(aes, &iv.into());
    StreamCipherCoreWrapper::from_core(core).apply_keystream(data);
}
