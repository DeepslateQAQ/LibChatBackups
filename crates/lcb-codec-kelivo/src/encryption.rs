//! KELIVENC envelopes. The caller checks which versions the target app supports.

use aes_gcm::{
    aead::consts::{U0, U12, U16},
    AeadInPlace, Aes256Gcm, KeyInit,
};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use chacha20poly1305::ChaCha20Poly1305;
use lcb_core::{Blob, Error};
use lcb_storage::BlobWriter;
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;
use std::io::{Read, Write};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"KELIVENC";
const HEADER_LEN: usize = 41;
const TAG_LEN: usize = 16;
const CHUNK: u64 = 1 << 20;
const MAX_PLAINTEXT: u64 = 16 << 30;

type Cipher = dyn AeadInPlace<NonceSize = U12, TagSize = U16, CiphertextOverhead = U0>;

enum Operation {
    Encrypt { version: u8, salt_and_prefix: [u8; 24] },
    Decrypt,
}

fn corrupt() -> Error {
    Error::new(
        "password.invalid_or_corrupt",
        "Incorrect password or corrupt encrypted backup",
    )
}

fn failed() -> Error {
    Error::new("encryption.failed", "Backup encryption operation failed")
}

fn password_bytes(password: &str) -> Result<&[u8], Error> {
    if password.is_empty() {
        return Err(Error::new("password.required", "A password is required"));
    }
    Ok(password.as_bytes())
}

pub(crate) fn decrypt(blob: &Blob, password: &str) -> Result<Blob, Error> {
    transform(blob, password_bytes(password)?, Operation::Decrypt)
}

pub(crate) fn encrypt(blob: &Blob, password: &str, algorithm: &str) -> Result<Blob, Error> {
    let password = password_bytes(password)?;
    let version = match algorithm {
        "aes256gcm" => 3,
        "chacha20poly1305" => 4,
        _ => {
            return Err(Error::new(
                "encryption.unsupported",
                "Unsupported backup encryption algorithm",
            ));
        }
    };
    let mut salt_and_prefix = [0; 24];
    getrandom::fill(&mut salt_and_prefix).map_err(|_| failed())?;
    transform(blob, password, Operation::Encrypt { version, salt_and_prefix })
}

fn chunk_count(length: u64) -> Result<u32, Error> {
    if length > MAX_PLAINTEXT {
        return Err(Error::new(
            "archive.limit_exceeded",
            "Encrypted backup exceeds the plaintext size limit",
        ));
    }
    // At most 16384 indices. Even an empty backup must authenticate the header.
    Ok(length.div_ceil(CHUNK).max(1) as u32)
}

fn derive_key(
    password: &[u8],
    header: &[u8; HEADER_LEN],
    key: &mut [u8; 32],
) -> Result<(), Error> {
    let salt = &header[9..25];
    if header[8] == 2 {
        pbkdf2_hmac::<Sha256>(password, salt, 600_000, key);
    } else {
        // The KDF costs are fixed by the version, not supplied by the archive.
        let params = Params::new(19 * 1024, 2, 1, Some(key.len())).map_err(|_| failed())?;
        let mut memory = Zeroizing::new(vec![Block::default(); params.block_count()]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into_with_memory(password, salt, key, memory.as_mut_slice())
            .map_err(|_| failed())?;
    }
    Ok(())
}

fn transform(blob: &Blob, password: &[u8], operation: Operation) -> Result<Blob, Error> {
    let mut input = blob.reader();
    let mut header = [0u8; HEADER_LEN];
    let encrypting = matches!(operation, Operation::Encrypt { .. });
    let length = match operation {
        Operation::Encrypt { version, salt_and_prefix } => {
            header[..8].copy_from_slice(MAGIC);
            header[8] = version;
            header[9..33].copy_from_slice(&salt_and_prefix);
            header[33..].copy_from_slice(&blob.len().to_be_bytes());
            blob.len()
        }
        Operation::Decrypt => {
            if blob.len() < HEADER_LEN as u64 {
                return Err(corrupt());
            }
            input.read_exact(&mut header)?;
            if !header.starts_with(MAGIC) {
                return Err(corrupt());
            }
            if !matches!(header[8], 2..=4) {
                return Err(Error::new(
                    "format.unsupported_version",
                    "Unsupported encrypted backup version",
                ));
            }
            u64::from_be_bytes(header[33..].try_into().map_err(|_| corrupt())?)
        }
    };
    let chunks = chunk_count(length)?;
    let encoded_len = HEADER_LEN as u64 + length + u64::from(chunks) * TAG_LEN as u64;
    if !encrypting && blob.len() != encoded_len {
        return Err(corrupt());
    }

    let mut key = Zeroizing::new([0u8; 32]);
    derive_key(password, &header, &mut key)?;
    let (aes, chacha);
    let cipher: &Cipher = if header[8] == 4 {
        chacha = ChaCha20Poly1305::new((&*key).into());
        &chacha
    } else {
        aes = Aes256Gcm::new((&*key).into());
        &aes
    };
    drop(key);

    let mut output = BlobWriter::new()?;
    if encrypting {
        output.write_all(&header)?;
    }
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&header[25..33]);
    let mut aad = [0u8; HEADER_LEN + 4];
    aad[..HEADER_LEN].copy_from_slice(&header);
    let mut buffer = Zeroizing::new(vec![0u8; length.min(CHUNK) as usize]);
    for index in 0..chunks {
        let counter = index.to_be_bytes();
        nonce[8..].copy_from_slice(&counter);
        aad[HEADER_LEN..].copy_from_slice(&counter);
        let remaining = length - u64::from(index) * CHUNK;
        let chunk = &mut buffer[..remaining.min(CHUNK) as usize];
        input.read_exact(chunk)?;
        if encrypting {
            let tag = cipher
                .encrypt_in_place_detached((&nonce).into(), &aad, chunk)
                .map_err(|_| failed())?;
            output.write_all(chunk)?;
            output.write_all(&tag)?;
        } else {
            let mut tag = [0u8; TAG_LEN];
            input.read_exact(&mut tag)?;
            cipher
                .decrypt_in_place_detached((&nonce).into(), &aad, chunk, (&tag).into())
                .map_err(|_| corrupt())?;
            output.write_all(chunk)?;
        }
    }
    // The private writer is dropped without exposing a Blob on any tag failure.
    Ok(output.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Vector {
        version: u8,
        size: usize,
        header: String,
        tags: Vec<String>,
        sha256: String,
    }

    fn hex<const N: usize>(text: &str) -> [u8; N] {
        assert_eq!(text.len(), 2 * N);
        std::array::from_fn(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
    }

    #[test]
    fn matches_independent_kelivenc_vectors() {
        // tests/encryption_vectors.py uses Python cryptography, not this codec.
        let vectors: Vec<Vector> = serde_json::from_str(include_str!(
            "../../../tests/conformance/kelivenc.json"
        ))
        .unwrap();
        let password = "synthetic-向量";
        let mut covered = std::collections::BTreeSet::new();
        for vector in vectors {
            let plain = Blob::from(vec![b'Z'; vector.size]);
            let encrypted = transform(
                &plain,
                password.as_bytes(),
                Operation::Encrypt {
                    version: vector.version,
                    salt_and_prefix: std::array::from_fn(|i| i as u8),
                },
            )
            .unwrap();
            assert_eq!(encrypted.read_at(0, 41).unwrap(), hex::<41>(&vector.header));
            assert_eq!(encrypted.sha256().unwrap(), vector.sha256);
            let mut offset = 41u64;
            let mut remaining = vector.size as u64;
            for tag in vector.tags {
                let count = remaining.min(1 << 20);
                remaining -= count;
                offset += count;
                assert_eq!(encrypted.read_at(offset, 16).unwrap(), hex::<16>(&tag));
                offset += 16;
            }
            assert_eq!(remaining, 0);
            assert_eq!(offset, encrypted.len());
            let decrypted = decrypt(&encrypted, password).unwrap();
            assert_eq!(decrypted.len(), vector.size as u64);
            assert_eq!(decrypted.sha256().unwrap(), plain.sha256().unwrap());
            covered.insert((vector.version, vector.size));
        }
        for version in 2..=4 {
            assert!(covered.contains(&(version, 0)));
            assert!(covered.contains(&(version, (1 << 20) + 7)));
        }
    }

    #[test]
    fn writes_fresh_salt_and_nonce_and_preserves_password_bytes() {
        let plain = Blob::from(b"binary\0payload".to_vec());
        let password = " pass\0word\n";
        for (algorithm, version) in [("aes256gcm", 3), ("chacha20poly1305", 4)] {
            let first = encrypt(&plain, password, algorithm).unwrap();
            let second = encrypt(&plain, password, algorithm).unwrap();
            let header = first.read_at(0, 41).unwrap();
            assert_eq!(&header[..8], b"KELIVENC");
            assert_eq!(header[8], version);
            let second_header = second.read_at(0, 41).unwrap();
            assert_ne!(&header[9..25], &second_header[9..25]);
            assert_ne!(&header[25..33], &second_header[25..33]);
            assert_eq!(&header[33..], &plain.len().to_be_bytes());
            let decoded = decrypt(&first, password).unwrap();
            assert_eq!(decoded.bytes().unwrap(), plain.bytes().unwrap());
            let error = decrypt(&first, password.trim()).unwrap_err();
            assert_eq!(error.code, "password.invalid_or_corrupt");
            assert!(!error.message.contains("pass\0word"));
        }
    }

    #[test]
    fn rejects_reordering_truncation_and_last_chunk_tampering() {
        let plain = Blob::from(vec![0x5a; 2 << 20]);
        let encrypted = encrypt(&plain, "secret", "aes256gcm").unwrap();
        let decoded = decrypt(&encrypted, "secret").unwrap();
        assert_eq!(decoded.sha256().unwrap(), plain.sha256().unwrap());
        let mut bytes = encrypted.bytes().unwrap();
        let block = (1 << 20) + 16;
        assert_eq!(bytes.len(), 41 + 2 * block);
        let reject = |bytes: &[u8]| {
            let error = decrypt(&Blob::from(bytes.to_vec()), "secret").unwrap_err();
            assert_eq!(error.code, "password.invalid_or_corrupt");
        };
        reject(&bytes[..bytes.len() - 1]);
        bytes.push(0);
        reject(&bytes);
        bytes.pop();
        for offset in [9, 25, 41 + block, bytes.len() - 1] {
            bytes[offset] ^= 1;
            reject(&bytes);
            bytes[offset] ^= 1;
        }
        bytes[41..].rotate_left(block);
        reject(&bytes);
        bytes[41..].rotate_right(block);
        // A matching new file size cannot legitimize a shorter authenticated length.
        bytes[33..41].copy_from_slice(&(1u64 << 20).to_be_bytes());
        reject(&bytes[..41 + block]);
    }

    #[test]
    fn empty_payload_requires_a_valid_tag() {
        let empty = Blob::from(Vec::new());
        let encrypted = encrypt(&empty, "secret", "chacha20poly1305").unwrap();
        let mut bytes = encrypted.bytes().unwrap();
        assert_eq!(bytes.len(), 41 + 16);
        for len in [0, 8, 40, 41, 56] {
            let err = decrypt(&Blob::from(bytes[..len].to_vec()), "secret").unwrap_err();
            assert_eq!(err.code, "password.invalid_or_corrupt");
        }
        bytes[41] ^= 1;
        let err = decrypt(&Blob::from(bytes), "secret").unwrap_err();
        assert_eq!(err.code, "password.invalid_or_corrupt");
    }

    #[test]
    fn rejects_wrong_magic_versions_lengths_and_missing_options() {
        let mut bytes = vec![0u8; 41 + 16];
        bytes[8] = 3;
        let reject = |bytes: &[u8]| decrypt(&Blob::from(bytes.to_vec()), "secret").unwrap_err().code;
        assert_eq!(reject(&bytes), "password.invalid_or_corrupt");
        bytes[..8].copy_from_slice(b"KELIVENC");
        for version in [0, 1, 5, 255] {
            bytes[8] = version;
            assert_eq!(reject(&bytes), "format.unsupported_version");
        }
        bytes[8] = 3;
        assert_eq!(chunk_count(16 << 30).unwrap(), 16_384);
        for length in [(16u64 << 30) + 1, u64::MAX] {
            bytes[33..41].copy_from_slice(&length.to_be_bytes());
            assert_eq!(reject(&bytes), "archive.limit_exceeded");
        }
        let blob = Blob::from(bytes);
        assert_eq!(decrypt(&blob, "").unwrap_err().code, "password.required");
        assert_eq!(encrypt(&blob, "", "aes256gcm").unwrap_err().code, "password.required");
        for name in ["", "v2", "unsupported"] {
            let error = encrypt(&blob, "secret", name).unwrap_err();
            assert_eq!(error.code, "encryption.unsupported");
        }
    }
}
