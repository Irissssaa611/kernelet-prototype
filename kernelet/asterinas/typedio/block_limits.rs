// SPDX-License-Identifier: MPL-2.0

//! Request sizing independent of the DMA and queue implementations.

pub(super) fn buffer_bytes(
    offset: usize,
    bytes: usize,
    budget: usize,
    page_size: usize,
    pages: usize,
) -> usize {
    bytes
        .min(budget)
        .min(pages * page_size - offset % page_size)
}

#[cfg(test)]
mod tests {
    use super::buffer_bytes;

    #[test]
    fn bounds_include_the_first_partial_page() {
        assert_eq!(
            buffer_bytes(512, 1 << 20, 1 << 20, 4096, 256),
            (1 << 20) - 512
        );
        assert_eq!(buffer_bytes(0, 4 << 20, 1 << 20, 4096, 256), 1 << 20);
        assert_eq!(buffer_bytes(4096, 512, 1 << 20, 4096, 256), 512);
        assert_eq!(buffer_bytes(512, 8192, 512, 4096, 256), 512);
    }

    #[test]
    fn large_unaligned_segment_is_covered_without_exceeding_either_limit() {
        let mut offset = 512;
        let mut remaining = 4 << 20;
        let mut chunks = std::vec::Vec::new();
        while remaining != 0 {
            let bytes = buffer_bytes(offset, remaining, 1 << 20, 4096, 256);
            assert!(bytes > 0 && bytes <= 1 << 20);
            assert!((offset % 4096 + bytes).div_ceil(4096) <= 256);
            chunks.push(bytes);
            offset += bytes;
            remaining -= bytes;
        }
        assert_eq!(chunks, [(1 << 20) - 512, 1 << 20, 1 << 20, 1 << 20, 512]);
    }
}
