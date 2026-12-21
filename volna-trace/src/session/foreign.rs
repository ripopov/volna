//! Content detection after a VTR magic miss.

use std::io::{BufRead, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;

use super::{MemoryBudget, Session, fst};
use crate::remote::memory::Reservation;

pub(super) trait Input: BufRead + Seek + Send {}
impl<T: BufRead + Seek + Send> Input for T {}
pub(super) type Progress<'a> = dyn FnMut(u64, Option<u64>) -> Result<()> + 'a;

#[cfg(not(target_family = "wasm"))]
#[inline(never)]
pub(super) fn from_file(
    path: std::path::PathBuf,
    mut file: std::fs::File,
    budget: Option<&MemoryBudget>,
    progress: &mut Progress<'_>,
) -> Result<Arc<dyn Session>> {
    file.rewind()?;
    let reader = std::io::BufReader::new(file);
    let capacity = reader.capacity() as u64;
    open(
        super::OpenSpec::Path(path).name(),
        Box::new(reader),
        capacity,
        budget,
        progress,
    )
}

#[inline(never)]
pub(super) fn from_bytes(
    name: String,
    bytes: Vec<u8>,
    budget: Option<&MemoryBudget>,
    progress: &mut Progress<'_>,
) -> Result<Arc<dyn Session>> {
    let capacity = bytes.capacity() as u64;
    open(
        name,
        Box::new(Cursor::new(bytes)),
        capacity,
        budget,
        progress,
    )
}

fn open(
    name: String,
    mut input: Box<dyn Input>,
    capacity: u64,
    budget: Option<&MemoryBudget>,
    progress: &mut Progress<'_>,
) -> Result<Arc<dyn Session>> {
    let budget = budget
        .cloned()
        .unwrap_or_else(|| MemoryBudget::new(2 << 30));
    let mut storage = budget.reserve(capacity)?;
    progress(0, None)?;
    // External gzip may contain an FST gzip wrapper. Never recursively
    // decompress arbitrary nested streams.
    if input.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        (input, storage) = expand(input, storage, None, progress)?;
    }
    if input.fill_buf()?.first() == Some(&254) {
        let length = input.seek(SeekFrom::End(0))?;
        input.rewind()?;
        let mut header = [0; 17];
        input
            .read_exact(&mut header)
            .context("truncated FST wrapper")?;
        let size = u64::from_be_bytes(header[1..9].try_into()?);
        ensure!(
            size.checked_add(1) == Some(length),
            "invalid FST wrapper length"
        );
        let expected = u64::from_be_bytes(header[9..].try_into()?);
        (input, storage) = expand(input, storage, Some(expected), progress)?;
        ensure!(
            input.fill_buf()?.first() == Some(&0),
            "invalid wrapped FST header"
        );
    }
    if input.fill_buf()?.first() == Some(&0) {
        return fst::open(name, input, storage, progress);
    }
    unsupported(input.fill_buf()?)
}

fn expand(
    input: Box<dyn Input>,
    storage: Reservation,
    expected: Option<u64>,
    progress: &mut Progress<'_>,
) -> Result<(Box<dyn Input>, Reservation)> {
    let mut decoder = std::io::BufReader::new(MultiGzDecoder::new(input));
    let prefix = decoder
        .fill_buf()
        .context("invalid or truncated gzip recording")?;
    if !matches!(prefix.first(), Some(0 | 254)) {
        return unsupported(prefix);
    }
    let budget = storage.budget();
    let mut expanded = budget.reserve(0)?;
    let mut bytes = Vec::new();
    let mut chunk = [0; 16384];
    loop {
        let n = decoder
            .read(&mut chunk)
            .context("invalid or truncated gzip recording")?;
        if n == 0 {
            break;
        }
        let end = bytes.len().checked_add(n).context("gzip size overflow")?;
        ensure!(
            expected.is_none_or(|size| end as u64 <= size),
            "FST wrapper exceeds declared length"
        );
        if end > bytes.capacity() {
            // A wrapper length is untrusted. Grow with actual output and avoid
            // charging speculative capacity past the remaining budget.
            let available = budget.limit().saturating_sub(budget.used());
            let target = expanded
                .bytes()
                .saturating_mul(2)
                .min(expected.unwrap_or(u64::MAX))
                .min(expanded.bytes().saturating_add(available))
                .max(end as u64);
            expanded.grow(target - expanded.bytes())?;
            bytes.try_reserve_exact(usize::try_from(target)? - bytes.len())?;
        }
        bytes.extend_from_slice(&chunk[..n]);
        progress(end as u64, expected)?;
    }
    ensure!(
        expected.is_none_or(|size| bytes.len() as u64 == size),
        "truncated FST wrapper payload"
    );
    Ok((Box::new(Cursor::new(bytes)), expanded))
}

fn unsupported<T>(prefix: &[u8]) -> Result<T> {
    let prefix = &prefix[..prefix.len().min(8192)];
    ensure!(!prefix.is_empty(), "empty recording");
    if prefix.starts_with(&[0xd9, 0xd9, 0xf7, 0x9f]) {
        bail!("unsupported FTR recording");
    }
    let mut words = prefix
        .split(u8::is_ascii_whitespace)
        .filter(|s| !s.is_empty());
    while let Some(word) = words.next() {
        match word {
            b"Kanata" => {
                let version = words.next().context("truncated Kanata header")?;
                ensure!(
                    version == b"0004",
                    "unsupported Kanata version {}",
                    String::from_utf8_lossy(version)
                );
                bail!(super::KanataImportRequired);
            }
            b"$comment" => ensure!(
                words.any(|s| s == b"$end"),
                "incomplete VCD comment in header"
            ),
            b"$date" | b"$version" | b"$timescale" | b"$scope" | b"$var" | b"$enddefinitions" => {
                ensure!(
                    words.any(|s| s == b"$end"),
                    "incomplete VCD declaration in header"
                );
                bail!("unsupported VCD recording");
            }
            _ => break,
        }
    }
    bail!("unrecognized recording: expected VTR or FST")
}
