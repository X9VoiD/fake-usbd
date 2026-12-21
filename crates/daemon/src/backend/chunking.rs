use std::sync::atomic::{AtomicBool, Ordering};

use super::BackendError;

pub const RAW_GADGET_LEGACY_MAX_IO_LEN: usize = 4096;

/// Writes `data` in one call when permitted, falling back to page-bounded,
/// packet-aligned chunks if the kernel rejects transfers larger than 4096 bytes
/// with `EINVAL` (pre-Linux 6.18 `raw_gadget.c`).
pub fn write_with_page_size_fallback<F, E>(
    data: &[u8],
    zero: bool,
    eff: usize,
    page_size_capped: &AtomicBool,
    is_einval: E,
    mut write_fn: F,
) -> Result<usize, BackendError>
where
    F: FnMut(&[u8], bool) -> Result<usize, BackendError>,
    E: Fn(&BackendError) -> bool,
{
    if data.len() <= RAW_GADGET_LEGACY_MAX_IO_LEN || !page_size_capped.load(Ordering::Acquire) {
        match write_fn(data, zero) {
            Ok(written) => return Ok(written),
            Err(err) if data.len() > RAW_GADGET_LEGACY_MAX_IO_LEN && is_einval(&err) => {
                page_size_capped.store(true, Ordering::Release);
            }
            Err(err) => return Err(err),
        }
    }

    if eff == 0 || eff > RAW_GADGET_LEGACY_MAX_IO_LEN {
        return Err(BackendError::Unsupported);
    }

    let chunk_len = (RAW_GADGET_LEGACY_MAX_IO_LEN / eff) * eff;
    let mut offset = 0usize;

    while offset < data.len() {
        let end = (offset + chunk_len).min(data.len());
        let chunk = &data[offset..end];
        let is_final = end == data.len();
        let chunk_zero = zero && is_final;

        match write_fn(chunk, chunk_zero) {
            Ok(written) => {
                let capped = written.min(chunk.len());
                if capped < chunk.len() {
                    if capped == 0 {
                        return Err(BackendError::PartialWrite {
                            bytes_written: offset,
                            source: Box::new(BackendError::Failed),
                        });
                    }
                    return Ok(offset + capped);
                }
                offset += capped;
            }
            Err(err) => {
                if offset > 0 {
                    return Err(BackendError::PartialWrite {
                        bytes_written: offset,
                        source: Box::new(err),
                    });
                }
                return Err(err);
            }
        }
    }

    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_einval(err: &BackendError) -> bool {
        matches!(err, BackendError::Io { errno: 22, .. })
    }

    #[test]
    fn small_write_succeeds_in_single_call_even_when_capped() {
        let capped = AtomicBool::new(true);
        let data = vec![0xAA; 1024];
        let mut calls = Vec::new();

        let written = write_with_page_size_fallback(
            &data,
            true,
            512,
            &capped,
            is_einval,
            |chunk, zero| {
                calls.push((chunk.len(), zero));
                Ok(chunk.len())
            },
        )
        .expect("single write should succeed");

        assert_eq!(written, 1024);
        assert_eq!(calls, vec![(1024, true)]);
    }

    #[test]
    fn large_write_tries_full_once_and_does_not_cap_on_success() {
        let capped = AtomicBool::new(false);
        let data = vec![0x55; 9000];
        let mut calls = Vec::new();

        let written = write_with_page_size_fallback(
            &data,
            true,
            512,
            &capped,
            is_einval,
            |chunk, zero| {
                calls.push((chunk.len(), zero));
                Ok(chunk.len())
            },
        )
        .expect("full write should succeed");

        assert_eq!(written, 9000);
        assert!(!capped.load(Ordering::Acquire));
        assert_eq!(calls, vec![(9000, true)]);
    }

    #[test]
    fn eff_zero_or_over_4096_succeeds_when_chunking_does_not_trigger() {
        for eff in [0usize, 4097, 8192] {
            let capped = AtomicBool::new(false);
            let data = vec![0x11; 5000];
            let written = write_with_page_size_fallback(
                &data,
                false,
                eff,
                &capped,
                is_einval,
                |chunk, _zero| Ok(chunk.len()),
            )
            .expect("uncapped write should not check eff");
            assert_eq!(written, 5000);
            assert!(!capped.load(Ordering::Acquire));
        }
    }

    #[test]
    fn eff_zero_or_over_4096_fails_with_unsupported_when_chunking_triggers() {
        for eff in [0usize, 4097] {
            let capped = AtomicBool::new(false);
            let data = vec![0x22; 5000];
            let err = write_with_page_size_fallback(
                &data,
                true,
                eff,
                &capped,
                is_einval,
                |chunk, _zero| {
                    if chunk.len() > 4096 {
                        Err(BackendError::Io {
                            op: "ep_write",
                            errno: 22,
                        })
                    } else {
                        Ok(chunk.len())
                    }
                },
            )
            .expect_err("invalid eff must fail when chunking triggers");
            assert_eq!(err, BackendError::Unsupported);
            assert!(capped.load(Ordering::Acquire));
        }
    }

    #[test]
    fn einval_on_large_write_latches_cap_and_chunks_by_non_power_of_two_eff() {
        let capped = AtomicBool::new(false);
        let eff = 300usize;
        // (4096 / 300) * 300 = 13 * 300 = 3900
        let data: Vec<u8> = (0..8200usize).map(|i| (i & 0xFF) as u8).collect();
        let mut calls = Vec::new();
        let mut received = Vec::new();

        let written = write_with_page_size_fallback(
            &data,
            true,
            eff,
            &capped,
            is_einval,
            |chunk, zero| {
                calls.push((chunk.len(), zero));
                if chunk.len() > 4096 {
                    return Err(BackendError::Io {
                        op: "ep_write",
                        errno: 22,
                    });
                }
                received.extend_from_slice(chunk);
                Ok(chunk.len())
            },
        )
        .expect("chunked write should succeed");

        assert!(capped.load(Ordering::Acquire));
        assert_eq!(written, 8200);
        assert_eq!(received, data);
        assert_eq!(
            calls,
            vec![(8200, true), (3900, false), (3900, false), (400, true)]
        );
    }

    #[test]
    fn non_einval_error_on_large_write_does_not_latch_cap() {
        let capped = AtomicBool::new(false);
        let data = vec![0x33; 5000];
        let err = write_with_page_size_fallback(
            &data,
            false,
            512,
            &capped,
            is_einval,
            |_chunk, _zero| Err(BackendError::Disconnected),
        )
        .expect_err("non-EINVAL error should propagate directly");

        assert_eq!(err, BackendError::Disconnected);
        assert!(!capped.load(Ordering::Acquire));
    }

    #[test]
    fn short_intermediate_write_of_zero_returns_partial_write() {
        let capped = AtomicBool::new(true);
        let data = vec![0x44; 9000];
        let mut call_idx = 0usize;

        let err = write_with_page_size_fallback(
            &data,
            true,
            512,
            &capped,
            is_einval,
            |chunk, _zero| {
                call_idx += 1;
                if call_idx == 1 {
                    Ok(chunk.len())
                } else {
                    Ok(0)
                }
            },
        )
        .expect_err("zero-byte intermediate chunk must fail");

        assert_eq!(
            err,
            BackendError::PartialWrite {
                bytes_written: 4096,
                source: Box::new(BackendError::Failed),
            }
        );
    }

    #[test]
    fn short_intermediate_write_nonzero_stops_and_returns_total() {
        let capped = AtomicBool::new(true);
        let data = vec![0x44; 9000];
        let mut calls = Vec::new();

        let written = write_with_page_size_fallback(
            &data,
            true,
            512,
            &capped,
            is_einval,
            |chunk, zero| {
                calls.push((chunk.len(), zero));
                if calls.len() == 1 {
                    Ok(chunk.len())
                } else {
                    Ok(100)
                }
            },
        )
        .expect("partial nonzero write should return cumulative bytes");

        assert_eq!(written, 4196);
        assert_eq!(calls, vec![(4096, false), (4096, false)]);
    }

    #[test]
    fn error_after_partial_progress_reports_cumulative_bytes_written() {
        let capped = AtomicBool::new(true);
        let data = vec![0x77; 10_000];
        let mut call_idx = 0usize;

        let err = write_with_page_size_fallback(
            &data,
            true,
            512,
            &capped,
            is_einval,
            |chunk, _zero| {
                call_idx += 1;
                match call_idx {
                    1 | 2 => Ok(chunk.len()),
                    _ => Err(BackendError::Disconnected),
                }
            },
        )
        .expect_err("error on third chunk should report PartialWrite");

        assert_eq!(
            err,
            BackendError::PartialWrite {
                bytes_written: 8192,
                source: Box::new(BackendError::Disconnected),
            }
        );
    }

    #[test]
    fn error_on_first_chunk_returns_original_error_without_partial_wrapper() {
        let capped = AtomicBool::new(true);
        let data = vec![0x88; 5000];

        let err = write_with_page_size_fallback(
            &data,
            false,
            512,
            &capped,
            is_einval,
            |_chunk, _zero| Err(BackendError::Interrupted),
        )
        .expect_err("error on first chunk should not wrap in PartialWrite");

        assert_eq!(err, BackendError::Interrupted);
    }
}
