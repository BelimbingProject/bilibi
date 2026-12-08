//! The export ZIP, written to a file on disk. A streamed file is copied into
//! it in chunks, so the export holds neither that file nor the bundle in
//! memory.
use bilibi_database::{Error, Result};
use bilibi_personal_data::File;
use std::io::Write;
use tokio::io::AsyncReadExt;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub(crate) struct Bundle {
    zip: ZipWriter<std::fs::File>,
    size: usize,
    limit: usize,
}

impl Bundle {
    /// `into` is an empty file; the bundle may not pass `limit` bytes.
    pub(crate) fn new(into: std::fs::File, limit: usize) -> Self {
        Self {
            zip: ZipWriter::new(into),
            size: 0,
            limit,
        }
    }

    /// Writes `file` at `path` and returns its content type. `Invalid` when
    /// the export would pass the limit. The caller does not pass
    /// [`File::Withheld`].
    pub(crate) async fn add(&mut self, path: &str, file: File) -> Result<String> {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o600);
        match file {
            File::Withheld(_) => Err(Error::Internal),
            File::Read {
                content_type,
                bytes,
            } => {
                self.charge(bytes.len() as u64)?;
                self.zip
                    .start_file(path, options)
                    .map_err(|_| Error::Internal)?;
                self.zip.write_all(&bytes).map_err(|_| Error::Internal)?;
                Ok(content_type)
            }
            File::Stream {
                content_type,
                len,
                mut reader,
            } => {
                self.charge(len)?;
                self.zip
                    .start_file(path, options)
                    .map_err(|_| Error::Internal)?;
                let mut buf = vec![0_u8; 64 * 1024];
                let mut got = 0_u64;
                loop {
                    let n = reader.read(&mut buf).await.map_err(|_| Error::Internal)?;
                    if n == 0 {
                        break;
                    }
                    got += n as u64;
                    if got > len {
                        return Err(Error::Internal);
                    }
                    self.zip.write_all(&buf[..n]).map_err(|_| Error::Internal)?;
                }
                if got != len {
                    return Err(Error::Internal);
                }
                Ok(content_type)
            }
        }
    }

    /// The finished ZIP. `Invalid` when it is larger than the limit.
    pub(crate) fn finish(self) -> Result<std::fs::File> {
        let file = self.zip.finish().map_err(|_| Error::Internal)?;
        let len = file.metadata().map_err(|_| Error::Internal)?.len();
        if len > self.limit as u64 {
            return Err(Error::Invalid);
        }
        Ok(file)
    }

    fn charge(&mut self, more: u64) -> Result<()> {
        let more = usize::try_from(more).map_err(|_| Error::Invalid)?;
        self.size = self.size.checked_add(more).ok_or(Error::Invalid)?;
        if self.size > self.limit {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
