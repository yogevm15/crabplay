//! SRP-6a client (RFC 5054 / RFC 2945) with the HAP pair-setup parameters:
//! SHA-512, the RFC 5054 3072-bit group, g = 5.
//!
//! ```text
//! k  = H(N | PAD(g))
//! x  = H(s | H(I | ":" | P))
//! A  = g^a % N
//! u  = H(PAD(A) | PAD(B))
//! S  = (B - k * g^x) ^ (a + u * x) % N
//! K  = H(S)
//! M1 = H(H(N) xor H(g) | H(I) | s | A | B | K)
//! M2 = H(A | M1 | K)
//! ```
//!
//! Byte conventions (those of srptools, which pyatv uses against Apple
//! devices): integers are hashed as minimal big-endian bytes except inside
//! `PAD()`, which left-pads to 384 bytes; the salt is hashed as received.
//!
//! Minimal and padded encodings differ only when a value has a leading
//! zero byte. [`SrpClient::new`] draws `a` after it has seen `B`, and draws
//! again until neither `A` nor `S` has a leading zero byte, so the only
//! value whose encoding could matter is the receiver's `B` (1 in 256).
//!
//! Usage (HAP pair-setup M2 → M3 → M4):
//!
//! ```ignore
//! let client = SrpClient::new(b"Pair-Setup", pin.as_bytes(), &salt, &server_b)?;
//! send_m3(client.public_key(), client.proof());
//! let session_key = client.verify(&server_m2)?; // 64 bytes
//! ```

use super::ring::{ct_eq, random_array, Sha512};
use crate::error::{Error, Result};
use crypto_bigint::{
    modular::runtime_mod::{DynResidue, DynResidueParams},
    CheckedAdd, Encoding, U3072 as Uint,
};

/// RFC 5054 Appendix A, 3072-bit group prime.
const PRIME_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33",
    "A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7",
    "ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864",
    "D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E2",
    "08E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
);
type Element = DynResidue<{ Uint::LIMBS }>;

fn element(value: &Uint) -> Element {
    static PARAMS: std::sync::LazyLock<DynResidueParams<{ Uint::LIMBS }>> =
        std::sync::LazyLock::new(|| DynResidueParams::new(&PRIME));
    DynResidue::new(value, *PARAMS)
}
#[cfg(test)]
pub fn prime_bytes() -> [u8; N_LEN] {
    PRIME.to_be_bytes()
}

const PRIME: Uint = Uint::from_be_hex(PRIME_HEX);

/// RFC 5054 3072-bit group generator.
pub const G: u8 = 5;

/// Byte length of N and of padded group elements.
pub const N_LEN: usize = 384;

/// Length of K, M1 and M2 (SHA-512).
pub const HASH_LEN: usize = 64;

/// HAP's fixed SRP username.
pub const HAP_USERNAME: &[u8] = b"Pair-Setup";

/// Bytes of randomness in the client private exponent `a`.
const PRIVATE_LEN: usize = 64;

fn hash(parts: &[&[u8]]) -> [u8; HASH_LEN] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

fn integer(bytes: &[u8]) -> Result<Uint> {
    let bytes = minimal(bytes);
    let mut padded = [0; N_LEN];
    let offset = N_LEN
        .checked_sub(bytes.len())
        .ok_or_else(|| Error::crypto("srp: integer too large"))?;
    padded[offset..].copy_from_slice(bytes);
    Ok(Uint::from_be_slice(&padded))
}

fn minimal(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[start..]
}

fn digest_integer(parts: &[&[u8]]) -> Uint {
    let mut padded = [0; N_LEN];
    padded[N_LEN - HASH_LEN..].copy_from_slice(&hash(parts));
    Uint::from_be_slice(&padded)
}

/// A client exchange after receiving the server's salt and public key `B`.
pub struct SrpClient {
    /// A, padded to 384 bytes (as sent in HAP's M3).
    public: Vec<u8>,
    m1: [u8; HASH_LEN],
    m2: [u8; HASH_LEN],
    key: [u8; HASH_LEN],
}

impl std::fmt::Debug for SrpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrpClient").finish_non_exhaustive()
    }
}

/// Values shared by all attempts with the same inputs.
struct Setup<'a> {
    user: &'a [u8],
    salt: &'a [u8],
    b_min: Vec<u8>,
    b_pad: Vec<u8>,
    /// (B - k*v) mod N.
    base: Element,
    x: Uint,
}

impl<'a> Setup<'a> {
    fn new(user: &'a [u8], password: &[u8], salt: &'a [u8], server_public: &[u8]) -> Result<Self> {
        let g = Uint::from_u64(G as u64);
        let b_pub = integer(server_public)
            .map_err(|_| Error::crypto("srp: server public key too large"))?;
        if b_pub >= PRIME {
            return Err(Error::crypto("srp: server public key out of range"));
        }
        if b_pub == Uint::ZERO {
            // B % N == 0 would make S predictable (RFC 5054 §2.5.4).
            return Err(Error::crypto("srp: server public key is zero mod N"));
        }
        let k = digest_integer(&[&PRIME.to_be_bytes(), &g.to_be_bytes()]);
        let x = digest_integer(&[salt, &hash(&[user, b":", password])]);
        let v = element(&g).pow_bounded_exp(&x, HASH_LEN * 8);
        let base = element(&b_pub) - element(&k) * v;
        Ok(Setup {
            b_min: minimal(&b_pub.to_be_bytes()).to_vec(),
            b_pad: b_pub.to_be_bytes().to_vec(),
            user,
            salt,
            base,
            x,
        })
    }

    /// Runs the exchange for private exponent `a`. Returns the client
    /// state and whether A or S had a leading zero byte.
    fn attempt(&self, a: &Uint, private_bits: usize) -> Result<(SrpClient, bool)> {
        let a_pub = element(&Uint::from_u64(G as u64))
            .pow_bounded_exp(a, private_bits)
            .retrieve();
        if a_pub == Uint::ZERO {
            return Err(Error::crypto("srp: degenerate private key"));
        }
        let a_pad = a_pub.to_be_bytes().to_vec();
        let a_min = minimal(&a_pub.to_be_bytes()).to_vec();
        let u = digest_integer(&[&a_pad, &self.b_pad]);
        if u == Uint::ZERO {
            return Err(Error::crypto("srp: scrambling parameter is zero"));
        }
        // The product of two SHA-512 digests fits in 1024 bits.
        let exp = u.wrapping_mul(&self.x).checked_add(a);
        let exp =
            Option::<Uint>::from(exp).ok_or_else(|| Error::crypto("srp: exponent overflow"))?;
        let secret = self
            .base
            .pow_bounded_exp(
                &exp,
                (private_bits.max(2 * HASH_LEN * 8) + 1).min(Uint::BITS),
            )
            .retrieve()
            .to_be_bytes();
        let s_min = minimal(&secret);
        let key = hash(&[s_min]);

        let hn = hash(&[&PRIME.to_be_bytes()]);
        let hg = hash(&[&[G]]);
        let mut hx = [0u8; HASH_LEN];
        for (o, (p, q)) in hx.iter_mut().zip(hn.iter().zip(&hg)) {
            *o = p ^ q;
        }
        let m1 = hash(&[
            &hx,
            &hash(&[self.user]),
            self.salt,
            &a_min,
            &self.b_min,
            &key,
        ]);
        let m2 = hash(&[&a_min, &m1, &key]);
        let ambiguous = a_min.len() < N_LEN || s_min.len() < N_LEN;
        Ok((
            SrpClient {
                public: a_pad,
                m1,
                m2,
                key,
            },
            ambiguous,
        ))
    }
}

impl SrpClient {
    /// Starts the client side with a random private exponent, given the
    /// username (HAP: [`HAP_USERNAME`]), the password (HAP: the PIN as
    /// ASCII), and the server's salt and public key `B` from the network.
    pub fn new(user: &[u8], password: &[u8], salt: &[u8], server_public: &[u8]) -> Result<Self> {
        let setup = Setup::new(user, password, salt, server_public)?;
        // Each draw has a ~2/256 chance of a leading-zero A or S; 64 draws
        // all failing is not going to happen with a working RNG.
        for _ in 0..64 {
            let a: [u8; PRIVATE_LEN] = random_array()?;
            let (client, ambiguous) = setup.attempt(&integer(&a)?, PRIVATE_LEN * 8)?;
            if !ambiguous {
                return Ok(client);
            }
        }
        Err(Error::crypto("srp: could not pick a private key"))
    }

    /// Like [`new`](Self::new) with a caller-chosen private exponent `a`
    /// (big-endian). For tests and transcripts; does not re-draw.
    #[cfg(test)]
    pub fn with_private(
        user: &[u8],
        password: &[u8],
        salt: &[u8],
        server_public: &[u8],
        private: &[u8],
    ) -> Result<Self> {
        let a = integer(private).map_err(|_| Error::crypto("srp: private key too large"))?;
        let setup = Setup::new(user, password, salt, server_public)?;
        Ok(setup.attempt(&a, Uint::BITS)?.0)
    }

    /// The client public key `A`, padded to 384 bytes.
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// The client proof `M1`.
    pub fn proof(&self) -> &[u8; HASH_LEN] {
        &self.m1
    }

    /// Checks the server proof `M2` (from the network) and returns the
    /// shared session key `K`.
    pub fn verify(self, server_proof: &[u8]) -> Result<[u8; HASH_LEN]> {
        if !ct_eq(server_proof, &self.m2) {
            return Err(Error::auth("srp: server proof mismatch (wrong PIN?)"));
        }
        Ok(self.key)
    }
}

/// The server side, for the tests' fake receivers (the sender never needs
/// it). Same conventions as [`SrpClient`].
#[cfg(test)]
pub struct SrpServer {
    user: Vec<u8>,
    salt: Vec<u8>,
    v: Element,
    b: Uint,
    /// B, padded to 384 bytes.
    public: Vec<u8>,
}

#[cfg(test)]
impl std::fmt::Debug for SrpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrpServer").finish_non_exhaustive()
    }
}

#[cfg(test)]
impl SrpServer {
    /// A server with a random 16-byte salt and private exponent.
    pub fn new(user: &[u8], password: &[u8]) -> Result<SrpServer> {
        let salt: [u8; 16] = random_array()?;
        let b: [u8; PRIVATE_LEN] = random_array()?;
        SrpServer::with_private(user, password, &salt, &b)
    }

    /// A server with a fixed salt and private exponent `b` (big-endian).
    pub fn with_private(
        user: &[u8],
        password: &[u8],
        salt: &[u8],
        private: &[u8],
    ) -> Result<SrpServer> {
        let g = Uint::from_u64(G as u64);
        let b = integer(private).map_err(|_| Error::crypto("srp: private key too large"))?;
        let k = digest_integer(&[&PRIME.to_be_bytes(), &g.to_be_bytes()]);
        let x = digest_integer(&[salt, &hash(&[user, b":", password])]);
        let v = element(&g).pow_bounded_exp(&x, HASH_LEN * 8);
        let b_pub = (element(&k) * v + element(&g).pow(&b)).retrieve();
        Ok(SrpServer {
            user: user.to_vec(),
            salt: salt.to_vec(),
            v,
            b,
            public: b_pub.to_be_bytes().to_vec(),
        })
    }

    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// `B`, padded to 384 bytes.
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// Checks the client's `A` and `M1`; returns `(M2, K)`.
    pub fn verify(
        &self,
        client_public: &[u8],
        client_proof: &[u8],
    ) -> Result<([u8; HASH_LEN], [u8; HASH_LEN])> {
        let a_pub = integer(client_public)
            .map_err(|_| Error::crypto("srp: client public key too large"))?;
        if a_pub >= PRIME || a_pub == Uint::ZERO {
            return Err(Error::crypto("srp: client public key out of range"));
        }
        let b_pub = minimal(&self.public);
        let u = digest_integer(&[&a_pub.to_be_bytes(), &self.public]);
        let secret = (element(&a_pub) * self.v.pow_bounded_exp(&u, HASH_LEN * 8))
            .pow(&self.b)
            .retrieve()
            .to_be_bytes();
        let key = hash(&[minimal(&secret)]);
        let hn = hash(&[&PRIME.to_be_bytes()]);
        let hg = hash(&[&[G]]);
        let mut hx = [0u8; HASH_LEN];
        for (o, (p, q)) in hx.iter_mut().zip(hn.iter().zip(&hg)) {
            *o = p ^ q;
        }
        let a_min = minimal(&a_pub.to_be_bytes()).to_vec();
        let m1 = hash(&[&hx, &hash(&[&self.user]), &self.salt, &a_min, b_pub, &key]);
        if !ct_eq(client_proof, &m1) {
            return Err(Error::auth("srp: client proof mismatch"));
        }
        Ok((hash(&[&a_min, &m1, &key]), key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::vectors;

    #[test]
    fn group_constants() {
        assert_eq!(PRIME.to_be_bytes()[0], 0xff);
        assert_eq!(PRIME.to_be_bytes()[383], 0xff);
        assert_eq!(PRIME.to_be_bytes()[8], 0xc9);
        // N is the 3072-bit safe prime: 2^(N-1) == 1 mod N.
        let nm1 = PRIME.wrapping_sub(&Uint::ONE);
        assert_eq!(element(&Uint::from_u64(2)).pow(&nm1).retrieve(), Uint::ONE);
    }

    #[test]
    fn transcripts() {
        let blocks = vectors::load("crypto/srp.txt");
        assert!(blocks.len() >= 7);
        for b in blocks {
            let name = b.name();
            let client = SrpClient::with_private(
                b.str("user").as_bytes(),
                b.str("password").as_bytes(),
                &b.hex("salt"),
                &b.hex("B"),
                &b.hex("a"),
            )
            .unwrap();
            assert_eq!(client.public_key(), &b.hex("A")[..], "{name}: A");
            assert_eq!(client.proof().to_vec(), b.hex("M1"), "{name}: M1");
            let key = client.verify(&b.hex("M2")).unwrap();
            assert_eq!(key.to_vec(), b.hex("K"), "{name}: K");
        }
    }

    #[test]
    fn server_transcripts() {
        for b in vectors::load("crypto/srp.txt") {
            let name = b.name();
            let server = SrpServer::with_private(
                b.str("user").as_bytes(),
                b.str("password").as_bytes(),
                &b.hex("salt"),
                &b.hex("b"),
            )
            .unwrap();
            assert_eq!(server.public_key(), &b.hex("B")[..], "{name}: B");
            let (m2, key) = server.verify(&b.hex("A"), &b.hex("M1")).unwrap();
            assert_eq!(m2.to_vec(), b.hex("M2"), "{name}: M2");
            assert_eq!(key.to_vec(), b.hex("K"), "{name}: K");
        }
    }

    #[test]
    fn round_trip_and_wrong_pin() {
        let server = SrpServer::new(HAP_USERNAME, b"1234").unwrap();
        let client =
            SrpClient::new(HAP_USERNAME, b"1234", server.salt(), server.public_key()).unwrap();
        let (m2, server_key) = server.verify(client.public_key(), client.proof()).unwrap();
        assert_eq!(client.verify(&m2).unwrap(), server_key);

        let wrong =
            SrpClient::new(HAP_USERNAME, b"4321", server.salt(), server.public_key()).unwrap();
        let err = server
            .verify(wrong.public_key(), wrong.proof())
            .unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::Auth);
        assert!(server.verify(&[0u8; 384], &[0u8; 64]).is_err());
    }

    #[test]
    fn rejects_bad_server_values() {
        let salt = [1u8; 16];
        let bad_proof = {
            let c = SrpClient::new(HAP_USERNAME, b"1234", &salt, &[2u8; 384]).unwrap();
            c.verify(&[0u8; 64]).unwrap_err()
        };
        assert_eq!(bad_proof.kind(), crate::error::ErrorKind::Auth);
        for bad in [
            vec![0u8; 384],
            PRIME.to_be_bytes().to_vec(),
            vec![0xffu8; 384],
            vec![1u8; 600],
        ] {
            assert!(SrpClient::new(HAP_USERNAME, b"1234", &salt, &bad).is_err());
        }
        let c = SrpClient::new(HAP_USERNAME, b"1234", &salt, &[2u8; 384]).unwrap();
        assert!(c.verify(&[]).is_err());
    }

    #[test]
    fn random_client_has_full_length_values() {
        let salt = [7u8; 16];
        let b_pub = [3u8; 384];
        for _ in 0..4 {
            let c = SrpClient::new(HAP_USERNAME, b"3939", &salt, &b_pub).unwrap();
            assert_eq!(c.public_key().len(), N_LEN);
            assert_ne!(c.public_key()[0], 0);
        }
    }
}
