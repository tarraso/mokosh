//! Compression support for Kudel protocol
//!
//! This module provides compression functionality for reducing payload sizes.
//! Supported algorithms:
//! - **Zstd**: Fast compression with good ratio (default level: 3)
//! - **Lz4**: Fastest compression with moderate ratio
//!
//! ## Example
//!
//! ```ignore
//! use kudel_protocol::compression::{Compressor, ZstdCompressor, CompressionType};
//!
//! let compressor = ZstdCompressor::new();
//! let data = b"Hello, Godot! This is a test message.".repeat(10);
//!
//! let compressed = compressor.compress(&data).unwrap();
//! println!("Original: {} bytes, Compressed: {} bytes", data.len(), compressed.len());
//!
//! let decompressed = compressor.decompress(&compressed).unwrap();
//! assert_eq!(data, decompressed.as_ref());
//! ```

use bytes::Bytes;
use thiserror::Error;

/// Compression errors
#[derive(Debug, Error)]
pub enum CompressionError {
    /// Zstd compression failed
    #[cfg(feature = "compression")]
    #[error("Zstd compression failed: {0}")]
    ZstdCompressionFailed(#[from] std::io::Error),

    /// Lz4 compression failed
    #[cfg(feature = "compression")]
    #[error("Lz4 compression failed: {0}")]
    Lz4CompressionFailed(String),

    /// Decompression failed
    #[error("Decompression failed: {0}")]
    DecompressionFailed(String),

    /// The original data is larger than the configured limit
    #[error("Payload exceeds the {max} byte decompressed size limit")]
    TooLarge { max: usize },
}

/// Default limit on the decompressed size of one payload (1 MiB).
///
/// A few kilobytes can expand to gigabytes, so the limit is checked before or while
/// decompressing, never after.
pub const DEFAULT_MAX_DECOMPRESSED_SIZE: usize = 1024 * 1024;

pub type CompressionResult<T> = Result<T, CompressionError>;

/// Compression type identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompressionType {
    /// No compression
    None,
    /// Zstd compression (fast, good ratio)
    Zstd,
    /// Lz4 compression (fastest, moderate ratio)
    Lz4,
}

impl CompressionType {
    /// Returns the name of the compression algorithm
    pub fn name(&self) -> &'static str {
        match self {
            CompressionType::None => "None",
            CompressionType::Zstd => "Zstd",
            CompressionType::Lz4 => "Lz4",
        }
    }
}

/// Trait for compression/decompression operations
pub trait Compressor: Send + Sync + Clone {
    /// Compresses the input data
    fn compress(&self, data: &[u8]) -> CompressionResult<Bytes>;

    /// Decompresses the input data
    fn decompress(&self, data: &[u8]) -> CompressionResult<Bytes>;

    /// Returns the compression type
    fn compression_type(&self) -> CompressionType;
}

/// No-op compressor that passes data through unchanged
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCompressor;

impl Compressor for NoCompressor {
    fn compress(&self, data: &[u8]) -> CompressionResult<Bytes> {
        Ok(Bytes::copy_from_slice(data))
    }

    fn decompress(&self, data: &[u8]) -> CompressionResult<Bytes> {
        Ok(Bytes::copy_from_slice(data))
    }

    fn compression_type(&self) -> CompressionType {
        CompressionType::None
    }
}

/// Zstd compressor implementation
///
/// Uses zstd compression with default compression level (3).
/// Provides good balance between speed and compression ratio.
#[cfg(feature = "compression")]
#[derive(Debug, Clone)]
pub struct ZstdCompressor {
    level: i32,
    max_size: usize,
}

#[cfg(feature = "compression")]
impl ZstdCompressor {
    /// Creates a new Zstd compressor with default level (3)
    pub fn new() -> Self {
        Self::with_level(3)
    }

    /// Creates a new Zstd compressor with custom compression level (1-22)
    ///
    /// - Level 1: Fastest, lowest ratio
    /// - Level 3: Default, good balance
    /// - Level 22: Slowest, highest ratio
    pub fn with_level(level: i32) -> Self {
        Self {
            level,
            max_size: DEFAULT_MAX_DECOMPRESSED_SIZE,
        }
    }

    /// Overrides the limit on uncompressed payload size. Use the same value on
    /// both ends: larger payloads are refused when sending and when receiving.
    pub fn with_max_size(mut self, max_size: usize) -> Self {
        self.max_size = max_size;
        self
    }
}

#[cfg(feature = "compression")]
impl Default for ZstdCompressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "compression")]
impl Compressor for ZstdCompressor {
    fn compress(&self, data: &[u8]) -> CompressionResult<Bytes> {
        check_size(data.len(), self.max_size)?;
        let compressed = zstd::encode_all(data, self.level)?;
        Ok(Bytes::from(compressed))
    }

    fn decompress(&self, data: &[u8]) -> CompressionResult<Bytes> {
        let decompressed = zstd::bulk::decompress(data, self.max_size).map_err(|e| {
            CompressionError::DecompressionFailed(format!("{e} (limit: {} bytes)", self.max_size))
        })?;
        Ok(Bytes::from(decompressed))
    }

    fn compression_type(&self) -> CompressionType {
        CompressionType::Zstd
    }
}

/// Lz4 compressor implementation
///
/// Uses lz4 compression for maximum speed.
/// Provides fastest compression with moderate ratio.
#[cfg(feature = "compression")]
#[derive(Debug, Clone)]
pub struct Lz4Compressor {
    max_size: usize,
}

#[cfg(feature = "compression")]
impl Lz4Compressor {
    /// Creates a new Lz4 compressor
    pub fn new() -> Self {
        Self {
            max_size: DEFAULT_MAX_DECOMPRESSED_SIZE,
        }
    }

    /// Overrides the limit on uncompressed payload size. Use the same value on
    /// both ends: larger payloads are refused when sending and when receiving.
    pub fn with_max_size(mut self, max_size: usize) -> Self {
        self.max_size = max_size;
        self
    }
}

#[cfg(feature = "compression")]
impl Default for Lz4Compressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "compression")]
impl Compressor for Lz4Compressor {
    fn compress(&self, data: &[u8]) -> CompressionResult<Bytes> {
        check_size(data.len(), self.max_size)?;
        // Prepend original size (u32 big-endian) for decompression
        let original_size = data.len() as u32;
        let compressed_data =
            lz4::block::compress(data, Some(lz4::block::CompressionMode::DEFAULT), false)
                .map_err(|e| CompressionError::Lz4CompressionFailed(e.to_string()))?;

        // Combine size prefix + compressed data
        let mut result = Vec::with_capacity(4 + compressed_data.len());
        result.extend_from_slice(&original_size.to_be_bytes());
        result.extend_from_slice(&compressed_data);

        Ok(Bytes::from(result))
    }

    fn decompress(&self, data: &[u8]) -> CompressionResult<Bytes> {
        // Extract original size from first 4 bytes
        if data.len() < 4 {
            return Err(CompressionError::DecompressionFailed(
                "Lz4 compressed data too short (missing size prefix)".to_string(),
            ));
        }

        let size_bytes: [u8; 4] = data[0..4].try_into().unwrap();
        let original_size = u32::from_be_bytes(size_bytes) as usize;
        // The prefix comes from the peer and decides how much memory is allocated.
        check_size(original_size, self.max_size)?;

        // Decompress the rest
        let compressed_data = &data[4..];
        let decompressed = lz4::block::decompress(compressed_data, Some(original_size as i32))
            .map_err(|e| CompressionError::DecompressionFailed(e.to_string()))?;

        Ok(Bytes::from(decompressed))
    }

    fn compression_type(&self) -> CompressionType {
        CompressionType::Lz4
    }
}

#[cfg(feature = "compression")]
fn check_size(size: usize, max: usize) -> CompressionResult<()> {
    if size > max {
        return Err(CompressionError::TooLarge { max });
    }
    Ok(())
}

#[cfg(all(test, feature = "compression"))]
mod tests {
    use super::*;

    #[test]
    fn decompression_bombs_are_refused() {
        let limit = 10_000;
        let bomb = vec![0; 50_000_000];
        let unlimited = ZstdCompressor::new().with_max_size(usize::MAX);
        let packed = unlimited.compress(&bomb).unwrap();
        assert!(packed.len() < 10_000);
        let zstd = ZstdCompressor::new().with_max_size(limit);
        assert!(zstd.decompress(&packed).is_err());

        let unlimited = Lz4Compressor::new().with_max_size(usize::MAX);
        let packed = unlimited.compress(&bomb).unwrap();
        let lz4 = Lz4Compressor::new().with_max_size(limit);
        assert!(lz4.decompress(&packed).is_err());
        // A lying size prefix must not trigger the allocation it asks for.
        assert!(matches!(
            lz4.decompress(&[0xff; 32]),
            Err(CompressionError::TooLarge { .. })
        ));
    }

    #[test]
    fn payload_at_the_limit_is_accepted_and_one_byte_more_is_not() {
        let zstd = ZstdCompressor::new().with_max_size(5_000);
        let lz4 = Lz4Compressor::new().with_max_size(5_000);
        let data = vec![7; 5_000];
        assert_eq!(
            zstd.decompress(&zstd.compress(&data).unwrap()).unwrap(),
            data
        );
        assert_eq!(lz4.decompress(&lz4.compress(&data).unwrap()).unwrap(), data);
        assert!(zstd.compress(&[7; 5_001]).is_err());
        assert!(lz4.compress(&[7; 5_001]).is_err());
    }

    #[test]
    fn test_zstd_compression() {
        let compressor = ZstdCompressor::new();
        let data = b"Hello, Godot! This is a test message.".repeat(10);

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
        // Compression should reduce size for repeated data
        assert!(compressed.len() < data.len());
    }

    #[test]
    fn test_zstd_empty_data() {
        let compressor = ZstdCompressor::new();
        let data = b"";

        let compressed = compressor.compress(data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_zstd_compression_levels() {
        let data = b"Test data for compression".repeat(100);

        let level1 = ZstdCompressor::with_level(1);
        let level10 = ZstdCompressor::with_level(10);

        let compressed1 = level1.compress(&data).unwrap();
        let compressed10 = level10.compress(&data).unwrap();

        // Higher level should produce smaller output
        assert!(compressed10.len() <= compressed1.len());

        // Both should decompress correctly
        assert_eq!(
            data.as_slice(),
            level1.decompress(&compressed1).unwrap().as_ref()
        );
        assert_eq!(
            data.as_slice(),
            level10.decompress(&compressed10).unwrap().as_ref()
        );
    }

    #[test]
    fn test_lz4_compression() {
        let compressor = Lz4Compressor::new();
        let data = b"Hello, Godot! This is a test message.".repeat(10);

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
        // Compression should reduce size for repeated data
        assert!(compressed.len() < data.len());
    }

    #[test]
    fn test_lz4_empty_data() {
        let compressor = Lz4Compressor::new();
        let data = b"";

        let compressed = compressor.compress(data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_compression_ratio() {
        let data = b"A".repeat(1000); // Highly compressible

        let zstd = ZstdCompressor::new();
        let lz4 = Lz4Compressor::new();

        let zstd_compressed = zstd.compress(&data).unwrap();
        let lz4_compressed = lz4.compress(&data).unwrap();

        println!("Original: {} bytes", data.len());
        println!(
            "Zstd: {} bytes ({}% of original)",
            zstd_compressed.len(),
            (zstd_compressed.len() * 100) / data.len()
        );
        println!(
            "Lz4: {} bytes ({}% of original)",
            lz4_compressed.len(),
            (lz4_compressed.len() * 100) / data.len()
        );

        // Both should achieve significant compression
        assert!(zstd_compressed.len() < data.len() / 10);
        assert!(lz4_compressed.len() < data.len() / 10);
    }

    #[test]
    fn test_compression_type() {
        let zstd = ZstdCompressor::new();
        let lz4 = Lz4Compressor::new();

        assert_eq!(zstd.compression_type(), CompressionType::Zstd);
        assert_eq!(lz4.compression_type(), CompressionType::Lz4);
    }

    #[test]
    fn test_zstd_large_data() {
        let compressor = ZstdCompressor::new();
        let data = vec![0xAB; 100_000]; // 100KB

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_lz4_large_data() {
        let compressor = Lz4Compressor::new();
        let data = vec![0xAB; 100_000]; // 100KB

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_lz4_compressed_data_too_short() {
        let compressor = Lz4Compressor::new();
        let too_short = b"\x00\x00"; // Less than 4 bytes

        let result = compressor.decompress(too_short);
        assert!(result.is_err());

        if let Err(CompressionError::DecompressionFailed(msg)) = result {
            assert!(msg.contains("too short"));
        } else {
            panic!("Expected DecompressionFailed error");
        }
    }

    #[test]
    fn test_compression_type_names() {
        assert_eq!(CompressionType::None.name(), "None");
        assert_eq!(CompressionType::Zstd.name(), "Zstd");
        assert_eq!(CompressionType::Lz4.name(), "Lz4");
    }

    #[test]
    fn test_zstd_random_data() {
        let compressor = ZstdCompressor::new();
        // Random data is typically incompressible
        let data = (0..1000).map(|i| (i * 17 + 13) as u8).collect::<Vec<_>>();

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_lz4_random_data() {
        let compressor = Lz4Compressor::new();
        // Random data is typically incompressible
        let data = (0..1000).map(|i| (i * 17 + 13) as u8).collect::<Vec<_>>();

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_zstd_invalid_compressed_data() {
        let compressor = ZstdCompressor::new();
        let invalid_data = b"this is not zstd compressed data!";

        let result = compressor.decompress(invalid_data);
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod basic_tests {
    use super::*;

    #[test]
    fn test_no_compressor() {
        let compressor = NoCompressor;
        let data = b"Hello, Godot!";

        let compressed = compressor.compress(data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        // NoCompressor should pass through unchanged
        assert_eq!(data.as_slice(), compressed.as_ref());
        assert_eq!(data.as_slice(), decompressed.as_ref());
        assert_eq!(compressor.compression_type(), CompressionType::None);
    }

    #[test]
    fn test_no_compressor_empty() {
        let compressor = NoCompressor;
        let data = b"";

        let compressed = compressor.compress(data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), compressed.as_ref());
        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_no_compressor_large_data() {
        let compressor = NoCompressor;
        let data = vec![0xAB; 100_000];

        let compressed = compressor.compress(&data).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();

        assert_eq!(data.as_slice(), compressed.as_ref());
        assert_eq!(data.as_slice(), decompressed.as_ref());
    }

    #[test]
    fn test_compression_type_eq() {
        assert_eq!(CompressionType::None, CompressionType::None);
        assert_ne!(CompressionType::None, CompressionType::Zstd);
        assert_ne!(CompressionType::Zstd, CompressionType::Lz4);
    }

    #[test]
    fn test_compression_type_names() {
        assert_eq!(CompressionType::None.name(), "None");
        assert_eq!(CompressionType::Zstd.name(), "Zstd");
        assert_eq!(CompressionType::Lz4.name(), "Lz4");
    }
}
