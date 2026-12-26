//! The legacy AirPlay profile uses AES-128-CTR for video and AES-128-CBC
//! for complete audio blocks, resetting the CBC IV for each packet.

use crate::error::{Error, Result};
#[cfg(test)]
use aes::cipher::BlockDecryptMut;
use aes::cipher::{BlockEncryptMut, InnerIvInit, IvState, KeyIvInit, StreamCipher};
pub use aes::Aes128 as Aes;

pub const BLOCK_LEN: usize = 16;

pub struct Ctr(ctr::Ctr128BE<Aes>);

impl Ctr {
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self(ctr::Ctr128BE::new(key.into(), iv.into()))
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        self.0.apply_keystream(data);
    }
}

fn check_blocks(data: &[u8]) -> Result<()> {
    if !data.len().is_multiple_of(BLOCK_LEN) {
        return Err(Error::crypto(format!(
            "aes-cbc: length {} is not a multiple of {BLOCK_LEN}",
            data.len()
        )));
    }
    Ok(())
}

/// CBC-encrypts whole blocks in place. On return `iv` holds the last
/// ciphertext block, so consecutive calls chain. Errors (and changes
/// nothing) if `data.len()` is not a multiple of 16.
pub fn cbc_encrypt(aes: &Aes, iv: &mut [u8; BLOCK_LEN], data: &mut [u8]) -> Result<()> {
    check_blocks(data)?;
    let mut mode = cbc::Encryptor::inner_iv_init(aes, (&*iv).into());
    for block in data.as_chunks_mut::<BLOCK_LEN>().0 {
        mode.encrypt_block_mut(aes::Block::from_mut_slice(block));
    }
    *iv = mode.iv_state().into();
    Ok(())
}

/// CBC-decrypts whole blocks in place. On return `iv` holds the last
/// ciphertext block, so consecutive calls chain. Errors (and changes
/// nothing) if `data.len()` is not a multiple of 16.
#[cfg(test)]
pub fn cbc_decrypt(aes: &Aes, iv: &mut [u8; BLOCK_LEN], data: &mut [u8]) -> Result<()> {
    check_blocks(data)?;
    let mut mode = cbc::Decryptor::inner_iv_init(aes, (&*iv).into());
    for block in data.as_chunks_mut::<BLOCK_LEN>().0 {
        mode.decrypt_block_mut(aes::Block::from_mut_slice(block));
    }
    *iv = mode.iv_state().into();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::vectors;
    use aes::cipher::KeyInit;

    fn arr16(v: Vec<u8>) -> [u8; 16] {
        v.try_into().unwrap()
    }

    #[test]
    fn sp800_38a_vectors() {
        let blocks = vectors::load("crypto/modes_sp800_38a.txt");
        assert!(blocks.len() >= 7);
        for b in blocks {
            let Ok(key) = <[u8; 16]>::try_from(b.hex("key")) else {
                continue;
            };
            let aes = Aes::new((&key).into());
            let iv = arr16(b.hex("iv"));
            let pt = b.hex("pt");
            let ct = b.hex("ct");
            match b.str("mode") {
                "cbc" => {
                    let mut buf = pt.clone();
                    let mut v = iv;
                    cbc_encrypt(&aes, &mut v, &mut buf).unwrap();
                    assert_eq!(buf, ct, "{}", b.name());
                    assert_eq!(&v[..], &ct[ct.len() - 16..]);
                    let mut v = iv;
                    cbc_decrypt(&aes, &mut v, &mut buf).unwrap();
                    assert_eq!(buf, pt, "{}", b.name());

                    // Chained block by block gives the same result.
                    let mut buf = pt.clone();
                    let mut v = iv;
                    for blk in buf.chunks_mut(16) {
                        cbc_encrypt(&aes, &mut v, blk).unwrap();
                    }
                    assert_eq!(buf, ct, "{} chained", b.name());
                }
                "ctr" => {
                    let mut buf = pt.clone();
                    Ctr::new(&key, &iv).apply(&mut buf);
                    assert_eq!(buf, ct, "{}", b.name());
                    // Every split point, in pieces, must match one-shot.
                    for split in 0..=pt.len() {
                        let mut buf = pt.clone();
                        let mut c = Ctr::new(&key, &iv);
                        let (a, rest) = buf.split_at_mut(split);
                        c.apply(a);
                        c.apply(rest);
                        assert_eq!(buf, ct, "{} split {split}", b.name());
                    }
                    // Byte-at-a-time.
                    let mut buf = pt.clone();
                    let mut c = Ctr::new(&key, &iv);
                    for byte in buf.chunks_mut(1) {
                        c.apply(byte);
                    }
                    assert_eq!(buf, ct, "{} bytewise", b.name());
                }
                m => panic!("unknown mode {m}"),
            }
        }
    }

    #[test]
    fn ctr_bulk_matches_blockwise() {
        // Exercise the 4-block path against the single-block path over
        // odd lengths and offsets.
        let key = [7u8; 16];
        let iv = [0xffu8; 16];
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31) as u8).collect();
        let mut reference = data.clone();
        let mut c = Ctr::new(&key, &iv);
        for b in reference.chunks_mut(1) {
            c.apply(b);
        }
        for piece in [1usize, 3, 15, 16, 17, 63, 64, 65, 200] {
            let mut buf = data.clone();
            let mut c = Ctr::new(&key, &iv);
            for chunk in buf.chunks_mut(piece) {
                c.apply(chunk);
            }
            assert_eq!(buf, reference, "piece {piece}");
        }
    }

    #[test]
    fn cbc_rejects_partial_blocks() {
        let aes = Aes::new((&[0; 16]).into());
        let mut iv = [0u8; 16];
        let mut buf = [1u8; 17];
        assert!(cbc_encrypt(&aes, &mut iv, &mut buf).is_err());
        assert!(cbc_decrypt(&aes, &mut iv, &mut buf).is_err());
        assert_eq!(buf, [1u8; 17]);
        assert_eq!(iv, [0u8; 16]);
        cbc_encrypt(&aes, &mut iv, &mut []).unwrap();
        assert_eq!(iv, [0u8; 16]);
    }

    /// Throughput check. Run with
    /// `cargo test --release ctr_throughput -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn ctr_throughput() {
        let key = [0x42; 16];
        let mut c = Ctr::new(&key, &[0; 16]);
        let mut buf = vec![0u8; 1 << 20];
        // Warm up.
        for _ in 0..16 {
            c.apply(&mut buf);
        }
        let rounds = 512;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            c.apply(&mut buf);
        }
        let secs = start.elapsed().as_secs_f64();
        let mbps = rounds as f64 / secs;
        println!("AES-128-CTR: {mbps:.0} MB/s ({rounds} MiB in {secs:.3}s)");
        std::hint::black_box(&buf);
        if !cfg!(debug_assertions) {
            assert!(mbps >= 200.0, "AES-128-CTR too slow: {mbps:.0} MB/s");
        }
    }
}
