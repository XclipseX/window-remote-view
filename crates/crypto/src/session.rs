use crate::{CryptoError, ReplayWindow};
use sha2::{Digest, Sha256};
use snow::StatelessTransportState;

/// Largest usable nonce (48-bit).
pub const MAX_NONCE: u64 = (1 << 48) - 1;
const TAG: usize = 16;
const AAD_DIGEST: usize = 16;
/// Bytes added by `seal` to the plaintext.
pub const SEAL_OVERHEAD: usize = TAG + AAD_DIGEST;

/// Established transport session using explicit nonces (UDP-safe).
///
/// Noise transport messages carry no AAD, so the AAD (outer header) is bound
/// by prepending a 16-byte SHA-256 digest of it to the plaintext *inside* the
/// AEAD; `open` verifies it after decryption. Header tampering is rejected.
pub struct Session {
    state: StatelessTransportState,
    replay: ReplayWindow,
    remote_static: Option<[u8; 32]>,
    handshake_hash: Vec<u8>,
}

/// Stack scratch limit for `seal` / `seal_into`: covers all standard MTU video/audio shards
/// without heap allocation.
const STACK_SEAL_SCRATCH: usize = 2048;

impl Session {
    pub(crate) fn new(state: StatelessTransportState, remote_static: Option<[u8; 32]>, handshake_hash: Vec<u8>) -> Self {
        Self { state, replay: ReplayWindow::new(), remote_static, handshake_hash }
    }

    /// Peer's authenticated static public key (TOFU pinning / fingerprint).
    pub fn remote_static(&self) -> Option<[u8; 32]> {
        self.remote_static
    }

    /// Channel-binding hash of the handshake (both sides get the same value).
    pub fn handshake_hash(&self) -> &[u8] {
        &self.handshake_hash
    }

    pub fn seal(&self, nonce_counter: u64, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut scratch = Vec::new();
        let mut out = Vec::with_capacity(AAD_DIGEST + plaintext.len() + TAG);
        self.seal_into(nonce_counter, aad, plaintext, &mut scratch, &mut out)?;
        Ok(out)
    }

    /// Seal `plaintext` bound to `aad` and append ciphertext+tag to `out`, reusing `scratch`
    /// (and avoiding heap allocation altogether for packets <= 2032 bytes). Rolls `out` back on error.
    pub fn seal_into(
        &self,
        nonce_counter: u64,
        aad: &[u8],
        plaintext: &[u8],
        scratch: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) -> Result<(), CryptoError> {
        if nonce_counter > MAX_NONCE {
            return Err(CryptoError::NonceOutOfRange);
        }
        let plain_len = AAD_DIGEST + plaintext.len();
        let start = out.len();
        out.resize(start + plain_len + TAG, 0);

        let write_res = if plain_len <= STACK_SEAL_SCRATCH {
            let mut stack_buf = [0u8; STACK_SEAL_SCRATCH];
            stack_buf[..AAD_DIGEST].copy_from_slice(&aad_digest(aad));
            stack_buf[AAD_DIGEST..plain_len].copy_from_slice(plaintext);
            self.state.write_message(nonce_counter, &stack_buf[..plain_len], &mut out[start..])
        } else {
            scratch.clear();
            scratch.reserve(plain_len);
            scratch.extend_from_slice(&aad_digest(aad));
            scratch.extend_from_slice(plaintext);
            self.state.write_message(nonce_counter, scratch, &mut out[start..])
        };

        match write_res {
            Ok(n) => {
                out.truncate(start + n);
                Ok(())
            }
            Err(e) => {
                out.truncate(start);
                Err(e.into())
            }
        }
    }

    pub fn open(&mut self, nonce_counter: u64, aad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut buf = Vec::new();
        let slice = self.open_into(nonce_counter, aad, ciphertext, &mut buf)?;
        let len = slice.len();
        buf.copy_within(AAD_DIGEST..AAD_DIGEST + len, 0);
        buf.truncate(len);
        Ok(buf)
    }

    /// Decrypt and authenticate `ciphertext` into `out` (reusing its allocation), returning the
    /// plaintext slice inside `out`.
    pub fn open_into<'a>(
        &mut self,
        nonce_counter: u64,
        aad: &[u8],
        ciphertext: &[u8],
        out: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], CryptoError> {
        if nonce_counter > MAX_NONCE {
            return Err(CryptoError::NonceOutOfRange);
        }
        if ciphertext.len() < SEAL_OVERHEAD {
            return Err(CryptoError::TooShort);
        }
        if !self.replay.check(nonce_counter) {
            return Err(CryptoError::Replay);
        }
        out.resize(ciphertext.len(), 0);
        let n = self
            .state
            .read_message(nonce_counter, ciphertext, out)
            .map_err(|_| CryptoError::AuthFailed)?;
        if n < AAD_DIGEST {
            return Err(CryptoError::AuthFailed);
        }
        out.truncate(n);
        let expect = aad_digest(aad);
        let mut diff = 0u8;
        for (a, b) in out[..AAD_DIGEST].iter().zip(expect.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return Err(CryptoError::AuthFailed);
        }
        self.replay.update(nonce_counter);
        Ok(&out[AAD_DIGEST..n])
    }
}

fn aad_digest(aad: &[u8]) -> [u8; AAD_DIGEST] {
    let d = Sha256::digest(aad);
    let mut o = [0u8; AAD_DIGEST];
    o.copy_from_slice(&d[..AAD_DIGEST]);
    o
}

