//! Copying one listed file into the export ZIP. A stream is written in chunks
//! so the export does not hold that file beside the bundle.
use bilibi_database::{Error, Result};
use bilibi_personal_data::File;
use std::io::{Cursor, Write};
use tokio::io::AsyncReadExt;
use zip::{write::SimpleFileOptions, ZipWriter};

/// Writes `file` at `path` and adds its uncompressed length to `size`.
/// `Invalid` when the export would pass `limit`. The caller does not pass
/// [`File::Withheld`].
pub(crate) async fn write(
    zip: &mut ZipWriter<Cursor<Vec<u8>>>,
    options: SimpleFileOptions,
    path: &str,
    file: File,
    size: &mut usize,
    limit: usize,
) -> Result<String> {
    match file {
        File::Withheld(_) => Err(Error::Internal),
        File::Read {
            content_type,
            bytes,
        } => {
            charge(size, bytes.len(), limit)?;
            zip.start_file(path, options).map_err(|_| Error::Internal)?;
            zip.write_all(&bytes).map_err(|_| Error::Internal)?;
            Ok(content_type)
        }
        File::Stream {
            content_type,
            len,
            mut reader,
        } => {
            let more = usize::try_from(len).map_err(|_| Error::Invalid)?;
            charge(size, more, limit)?;
            zip.start_file(path, options).map_err(|_| Error::Internal)?;
            let mut buf = [0_u8; 64 * 1024];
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
                zip.write_all(&buf[..n]).map_err(|_| Error::Internal)?;
            }
            if got != len {
                return Err(Error::Internal);
            }
            Ok(content_type)
        }
    }
}

fn charge(size: &mut usize, more: usize, limit: usize) -> Result<()> {
    *size = size.checked_add(more).ok_or(Error::Invalid)?;
    if *size > limit {
        return Err(Error::Invalid);
    }
    Ok(())
}
