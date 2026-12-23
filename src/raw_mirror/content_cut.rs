//! Chunk boundaries that follow the content instead of fixed offsets.
//!
//! Some agents rewrite their whole session file on every save. Text that grows
//! near the start then shifts every later byte, and no chunk at a fixed offset
//! matches the previous capture. A boundary chosen from the bytes just before it
//! moves along with them, so the chunks after a change stay the same.

/// Target chunk size of a source of up to 8 MiB.
const MIN_AVERAGE_BYTES: u64 = 64 * 1024;
/// Four times this is the codec's limit for one decoded chunk.
const MAX_AVERAGE_BYTES: u64 = 1024 * 1024;
/// Larger sources get larger chunks, which bounds the size of the manifest.
const TARGET_CHUNKS: u64 = 128;
/// Bytes that decide a boundary: one per bit of the rolling hash.
const WINDOW_BYTES: usize = 64;

/// One fixed value per byte (splitmix64). A different table would move every
/// boundary and store each rewritten source once more.
static GEAR: [u64; 256] = {
    let mut table = [0_u64; 256];
    let mut index = 0;
    while index < table.len() {
        let mut value = (index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[index] = value ^ (value >> 31);
        index += 1;
    }
    table
};

/// Largest chunk of a source of this size, four times the target size.
pub(super) fn max_chunk_bytes(source_bytes: u64) -> usize {
    let average = (source_bytes / TARGET_CHUNKS)
        .next_power_of_two()
        .clamp(MIN_AVERAGE_BYTES, MAX_AVERAGE_BYTES);
    4 * average as usize
}

/// Length of the chunk at the start of `bytes`, which holds either `max_chunk`
/// bytes or the rest of the source.
pub(super) fn next_chunk(bytes: &[u8], max_chunk: usize) -> usize {
    let average = max_chunk / 4;
    let shortest = average / 4;
    let longest = bytes.len().min(max_chunk);
    // The upper bits depend on the whole window, the lower ones on a few bytes.
    let average = average as u64;
    let boundary = (average - 1) << (average.leading_zeros() + 1);
    let mut hash = 0_u64;
    for (index, byte) in bytes
        .iter()
        .enumerate()
        .take(longest)
        .skip(shortest - WINDOW_BYTES)
    {
        hash = (hash << 1).wrapping_add(GEAR[usize::from(*byte)]);
        if index >= shortest && hash & boundary == 0 {
            return index + 1;
        }
    }
    longest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(seed: u64, bytes: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes + 64);
        let mut line = 0_u64;
        while out.len() < bytes {
            let digest = blake3::hash(&[seed.to_le_bytes(), line.to_le_bytes()].concat());
            out.extend_from_slice(digest.to_hex().as_bytes());
            line += 1;
        }
        out.truncate(bytes);
        out
    }

    fn chunks(source: &[u8]) -> Vec<&[u8]> {
        let max_chunk = max_chunk_bytes(source.len() as u64);
        let mut rest = source;
        let mut chunks = Vec::new();
        while !rest.is_empty() {
            let cut = next_chunk(&rest[..rest.len().min(max_chunk)], max_chunk);
            chunks.push(&rest[..cut]);
            rest = &rest[cut..];
        }
        chunks
    }

    #[test]
    fn chunk_sizes_stay_within_their_limits() {
        assert_eq!(max_chunk_bytes(0), 256 * 1024);
        assert_eq!(max_chunk_bytes(8 * 1024 * 1024), 256 * 1024);
        assert_eq!(max_chunk_bytes(9 * 1024 * 1024), 512 * 1024);
        assert_eq!(
            max_chunk_bytes(u64::MAX / 2),
            crate::raw_mirror::codec::MAX_DECODED_CHUNK_BYTES
        );
        // Varied text, one repeated byte that never matches, and every short length.
        for source in [text(1, 3_000_000), vec![b'a'; 1_000_000], text(2, 65_536)] {
            let max_chunk = max_chunk_bytes(source.len() as u64);
            let parts = chunks(&source);
            assert_eq!(parts.concat(), source);
            let (last, full) = parts.split_last().unwrap();
            assert!(!last.is_empty() && last.len() <= max_chunk);
            for part in full {
                assert!(part.len() > max_chunk / 16 && part.len() <= max_chunk);
            }
        }
        for length in 1..200 {
            assert_eq!(next_chunk(&text(3, length), 256 * 1024), length);
        }
        // About 3,000,000 / (64 KiB + the 16 KiB minimum) chunks.
        let count = chunks(&text(1, 3_000_000)).len();
        assert!((20..=60).contains(&count), "{count} chunks");
    }

    #[test]
    fn a_change_only_replaces_the_chunks_around_it() {
        let source = text(7, 3_000_000);
        let before: std::collections::HashSet<_> = chunks(&source).into_iter().collect();
        for (at, removed, inserted) in [
            (10, 0, 3),
            (10, 5, 0),
            (1_500_000, 0, 1),
            (1_500_000, 900, 40_000),
            (2_999_990, 0, 500),
        ] {
            let mut edited = source.clone();
            edited.splice(at..at + removed, text(8, inserted));
            let after = chunks(&edited);
            let fresh = after.iter().filter(|part| !before.contains(*part)).count();
            assert!(
                (1..=5).contains(&fresh),
                "{fresh} of {} chunks are new after {removed} bytes became {inserted} at {at}",
                after.len()
            );
        }
        // Control: with fixed offsets one inserted byte leaves no chunk intact.
        let fixed: std::collections::HashSet<_> = source.chunks(64 * 1024).collect();
        let mut edited = source.clone();
        edited.insert(10, b'x');
        assert!(edited.chunks(64 * 1024).all(|part| !fixed.contains(part)));
    }
}
