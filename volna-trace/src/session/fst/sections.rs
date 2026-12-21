//! Check section boundaries and size decoder workspaces without decoding samples.

use super::{Input, Progress};
use anyhow::{Context, Result, ensure};
use std::io::SeekFrom;

pub(super) struct Layout {
    pub handles: usize,
    pub resident: u64,
    pub opening: u64,
    pub loading: u64,
}

fn number(input: &mut dyn Input) -> Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

fn varint(input: &mut dyn Input) -> Result<u64> {
    let mut value = 0;
    for shift in (0..63).step_by(7) {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        value |= u64::from(byte[0] & 127) << shift;
        if byte[0] < 128 {
            return Ok(value);
        }
    }
    anyhow::bail!("oversized FST length")
}

fn data(input: &mut dyn Input, end: u64, handles: u64, recording: (u64, u64)) -> Result<u64> {
    let start = number(input)?;
    let stop = number(input)?;
    ensure!(
        recording.0 <= start && start <= stop && stop <= recording.1,
        "FST section outside recording range"
    );
    let traversal = number(input)?;
    let raw = varint(input)?;
    let packed = varint(input)?;
    ensure!(varint(input)? == handles, "invalid FST frame handles");
    let frame_end = input
        .stream_position()?
        .checked_add(packed)
        .filter(|n| *n < end - 32)
        .context("invalid FST frame size")?;
    input.seek(SeekFrom::Start(frame_end))?;
    ensure!(varint(input)? <= handles, "invalid FST change handles");
    let changes = input.stream_position()?;
    input.seek(SeekFrom::Start(end - 24))?;
    let times = number(input)?;
    let compressed = number(input)?;
    let count = number(input)?;
    ensure!(
        count <= times
            && u32::try_from(count).is_ok()
            && compressed < (end - 32).saturating_sub(changes),
        "invalid FST time table"
    );
    let index = end - 32 - compressed;
    input.seek(SeekFrom::Start(index))?;
    let chain = number(input)?;
    ensure!(chain < index - changes, "invalid FST change index");
    // fst-reader addresses the combined stream and its offsets with u32.
    ensure!(
        u32::try_from(traversal).is_ok() && u32::try_from(index - changes - chain).is_ok(),
        "oversized FST change data"
    );
    // fst-reader keeps one section's times, handle pointers and selected streams.
    Ok(traversal
        .saturating_mul(2)
        .saturating_add(handles * 32)
        .saturating_add(count.saturating_mul(12))
        .saturating_add(raw.max(times).max(chain))
        .saturating_add(packed.max(compressed)))
}

pub(super) fn inspect(input: &mut dyn Input, progress: &mut Progress<'_>) -> Result<Layout> {
    let length = input.seek(SeekFrom::End(0))?;
    let mut offset = 0;
    let mut recording = (0, 0);
    let mut handles = 0;
    let mut sections = 0u64;
    let mut declared = 0;
    let mut opening = 0;
    let mut loading = 0;
    let mut hierarchy = false;
    let mut geometry = false;
    while offset < length {
        progress(offset, Some(length))?;
        input.seek(SeekFrom::Start(offset))?;
        ensure!(
            length - offset >= 9,
            "truncated FST section header at {offset}"
        );
        let mut tag = [0];
        input.read_exact(&mut tag)?;
        let size = number(input)?;
        ensure!(
            size >= 8 && size < length - offset,
            "invalid or truncated FST section at {offset}"
        );
        let end = offset + size + 1;
        match tag[0] {
            0 => {
                ensure!(
                    offset == 0 && size == 329,
                    "unsupported FST header at {offset}"
                );
                recording = (number(input)?, number(input)?);
                ensure!(recording.0 <= recording.1, "reversed FST time range");
                input.seek(SeekFrom::Start(41))?;
                let scopes = number(input)?;
                let vars = number(input)?;
                handles = number(input)?;
                declared = number(input)?;
                ensure!(
                    handles <= vars && vars < u64::from(u32::MAX) && scopes < u64::from(u32::MAX),
                    "invalid FST declaration counts"
                );
                input.seek(SeekFrom::Start(322))?;
                ensure!(number(input)? == 0, "FST time offsets are unsupported");
            }
            1 | 5 | 8 => {
                ensure!(size >= 68, "truncated FST change section");
                loading = loading.max(data(input, end, handles, recording)?);
                sections += 1;
            }
            2 => {
                ensure!(
                    size > 8 && varint(input)? == 0,
                    "FST dump-off regions are unsupported"
                );
            }
            3 => {
                ensure!(!geometry && size >= 24, "invalid FST geometry section");
                geometry = true;
                let raw = number(input)?;
                ensure!(
                    number(input)? == handles && (handles..=handles * 5).contains(&raw),
                    "invalid FST geometry size"
                );
                opening = opening.max(raw.saturating_add(size));
            }
            4 | 6 | 7 => {
                ensure!(!hierarchy && size > 16, "invalid FST hierarchy section");
                ensure!(
                    tag[0] != 4 || size >= 26,
                    "truncated FST hierarchy gzip header"
                );
                hierarchy = true;
                let raw = number(input)?;
                let intermediate = if tag[0] == 7 { varint(input)? } else { 0 };
                ensure!(
                    input.stream_position()? < end && (tag[0] != 7 || intermediate > 0),
                    "invalid FST hierarchy payload"
                );
                opening = opening.max(raw.saturating_add(intermediate).saturating_add(size));
            }
            255 => {}
            tag => anyhow::bail!("unsupported FST section {tag} at {offset}"),
        }
        offset = end;
    }
    ensure!(
        geometry && hierarchy && sections == declared,
        "incomplete FST recording"
    );
    ensure!(
        isize::try_from(opening.max(loading)).is_ok(),
        "FST decoder workspace too large"
    );
    input.rewind()?;
    Ok(Layout {
        handles: handles as usize,
        resident: handles * (4 + size_of::<crate::data::SignalShape>() as u64)
            + sections.saturating_mul(80),
        opening,
        loading,
    })
}
