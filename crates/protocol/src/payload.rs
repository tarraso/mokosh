//! Opening received payloads: the counterpart of compress-then-encrypt on send.

use crate::compression::{CompressionError, CompressionType, Compressor};
use crate::encryption::{EncryptionError, EncryptionType, Encryptor};
use crate::{Envelope, EnvelopeFlags};

/// Why a received payload was refused.
#[derive(Debug, thiserror::Error)]
pub enum PayloadError {
    #[error("payload is encrypted but no encryption is configured")]
    UnexpectedEncryption,

    /// Accepting it would let anyone bypass encryption by clearing the flag.
    #[error("payload is not encrypted but encryption is configured")]
    MissingEncryption,

    #[error("payload is compressed but no compression is configured")]
    UnexpectedCompression,

    #[error(transparent)]
    Decryption(#[from] EncryptionError),

    #[error(transparent)]
    Decompression(#[from] CompressionError),
}

/// Decrypts and decompresses `envelope` in place and clears the matching flags.
///
/// Compression is optional per message, encryption is not: once an encryptor is
/// configured, plaintext game messages are refused.
pub fn open_payload<C: Compressor, E: Encryptor>(
    envelope: &mut Envelope,
    compressor: &C,
    encryptor: &E,
) -> Result<(), PayloadError> {
    let encrypted = envelope.flags.contains(EnvelopeFlags::ENCRYPTED);
    let compressed = envelope.flags.contains(EnvelopeFlags::COMPRESSED);
    match (encrypted, encryptor.encryption_type()) {
        (true, EncryptionType::None) => return Err(PayloadError::UnexpectedEncryption),
        (false, EncryptionType::None) => {}
        (false, _) => return Err(PayloadError::MissingEncryption),
        (true, _) => envelope.payload = encryptor.decrypt(&envelope.payload)?,
    }
    if compressed {
        if compressor.compression_type() == CompressionType::None {
            return Err(PayloadError::UnexpectedCompression);
        }
        envelope.payload = compressor.decompress(&envelope.payload)?;
    }
    envelope
        .flags
        .remove(EnvelopeFlags::ENCRYPTED | EnvelopeFlags::COMPRESSED);
    envelope.payload_len = envelope.payload.len() as u32;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compression::NoCompressor;
    use crate::encryption::{ChaCha20Poly1305Encryptor, NoEncryptor};

    fn envelope(flags: EnvelopeFlags, payload: impl Into<bytes::Bytes>) -> Envelope {
        Envelope::new_simple(1, 1, 0, 100, 1, flags, payload.into())
    }

    #[test]
    fn encrypted_payload_round_trips_and_clears_the_flag() {
        let encryptor = ChaCha20Poly1305Encryptor::new(&[7; 32]);
        let flags = EnvelopeFlags::ENCRYPTED | EnvelopeFlags::RELIABLE;
        let mut env = envelope(flags, encryptor.encrypt(b"secret").unwrap());
        open_payload(&mut env, &NoCompressor, &encryptor).unwrap();
        assert_eq!(&env.payload[..], b"secret");
        assert_eq!(env.flags, EnvelopeFlags::RELIABLE);
        env.validate().unwrap();
    }

    #[test]
    fn plaintext_is_refused_when_encryption_is_configured() {
        let encryptor = ChaCha20Poly1305Encryptor::new(&[7; 32]);
        let mut env = envelope(EnvelopeFlags::RELIABLE, "forged");
        assert!(matches!(
            open_payload(&mut env, &NoCompressor, &encryptor),
            Err(PayloadError::MissingEncryption)
        ));
    }

    #[test]
    fn wrong_key_and_unconfigured_flags_are_refused() {
        let sealed = ChaCha20Poly1305Encryptor::new(&[1; 32])
            .encrypt(b"secret")
            .unwrap();
        let mut env = envelope(EnvelopeFlags::ENCRYPTED, sealed);
        assert!(matches!(
            open_payload(
                &mut env.clone(),
                &NoCompressor,
                &ChaCha20Poly1305Encryptor::new(&[2; 32])
            ),
            Err(PayloadError::Decryption(_))
        ));
        assert!(matches!(
            open_payload(&mut env, &NoCompressor, &NoEncryptor),
            Err(PayloadError::UnexpectedEncryption)
        ));
        let mut env = envelope(EnvelopeFlags::COMPRESSED, "x");
        assert!(matches!(
            open_payload(&mut env, &NoCompressor, &NoEncryptor),
            Err(PayloadError::UnexpectedCompression)
        ));
    }
}
