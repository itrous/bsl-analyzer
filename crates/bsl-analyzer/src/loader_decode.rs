//! Strict loader decoding with short-lived workers for large boot batches.

use std::sync::Arc;

use rayon::{prelude::*, ThreadPool, ThreadPoolBuilder};

const FILES_PER_CHUNK: usize = 64;
const MAX_WORKERS: usize = 4;

/// Keep arrival order and allocate every shared text on the owning thread.
pub(crate) fn decode_files<P: Send>(
    files: Vec<(P, Option<Vec<u8>>)>,
    initial_load: bool,
) -> Vec<(P, Option<Arc<str>>)> {
    let _span =
        tracing::debug_span!("decode_loader_files", files = files.len(), initial_load).entered();
    if !initial_load || files.len() < FILES_PER_CHUNK {
        return decode_with_pool(files, None);
    }
    let workers =
        std::thread::available_parallelism().map_or(1, |count| count.get()).min(MAX_WORKERS);
    if workers <= 1 {
        return decode_with_pool(files, None);
    }

    decode_scoped(
        files,
        ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("BslBootUtf8{index}")),
    )
}

fn decode_scoped<P: Send>(
    files: Vec<(P, Option<Vec<u8>>)>,
    builder: ThreadPoolBuilder,
) -> Vec<(P, Option<Arc<str>>)> {
    let mut pending = Some(files);
    // This pool accepts only owned buffers, so waiting cannot steal a query or a
    // disk/event-loop task. Scoped workers all finish before the next owner write.
    let result = builder.build_scoped(
        |thread| thread.run(),
        |pool| {
            decode_with_pool(pending.take().expect("pool starts with the loader batch"), Some(pool))
        },
    );
    match result {
        Ok(decoded) => decoded,
        Err(error) => {
            tracing::warn!(%error, "boot UTF-8 worker creation failed; decoding serially");
            decode_with_pool(pending.expect("failed pool leaves the loader batch owned"), None)
        }
    }
}

fn decode_with_pool<P: Send>(
    files: Vec<(P, Option<Vec<u8>>)>,
    pool: Option<&ThreadPool>,
) -> Vec<(P, Option<Arc<str>>)> {
    let Some(pool) = pool else {
        return files
            .into_iter()
            .map(|(path, bytes)| {
                (path, bytes.and_then(|bytes| String::from_utf8(bytes).ok().map(Arc::from)))
            })
            .collect();
    };

    let mut decoded = Vec::with_capacity(files.len());
    let mut files = files.into_iter();
    while files.len() > 0 {
        let chunk: Vec<_> = files.by_ref().take(FILES_PER_CHUNK).collect();
        let validated: Vec<_> = pool.install(|| {
            chunk
                .into_par_iter()
                .map(|(path, bytes)| (path, bytes.and_then(|bytes| String::from_utf8(bytes).ok())))
                .collect()
        });
        // Moving the original raw allocation through String avoids worker-side
        // allocations for text. Release it as the owner creates each Arc.
        decoded.extend(validated.into_iter().map(|(path, text)| (path, text.map(Arc::from))));
    }
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn buffers() -> Vec<(usize, Option<Vec<u8>>)> {
        (0..200)
            .map(|index| {
                (
                    index,
                    match index % 5 {
                        0 => None,
                        1 => Some(vec![0xff]),
                        2 => Some(Vec::new()),
                        3 => Some("\u{feff}Кириллица\r\n".as_bytes().to_vec()),
                        _ => Some("Строка\r\n".repeat(20000).into_bytes()),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn boot_live_and_serial_fallback_preserve_order_bytes_and_failures() {
        let expected = buffers()
            .into_iter()
            .map(|(index, bytes)| {
                (
                    index,
                    bytes
                        .and_then(|bytes| base_db::decode_disk_bytes(&bytes).map(Arc::<str>::from)),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(decode_files(buffers(), false), expected);
        assert_eq!(decode_files(buffers(), true), expected);
        assert_eq!(decode_with_pool(buffers(), None), expected);
        assert!(decode_files::<usize>(Vec::new(), true).is_empty());
    }

    #[test]
    fn scoped_workers_exit_before_the_batch_returns() {
        let started = Arc::new(AtomicUsize::new(0));
        let exited = Arc::new(AtomicUsize::new(0));
        let start_count = Arc::clone(&started);
        let exit_count = Arc::clone(&exited);
        let result = decode_scoped(
            buffers(),
            ThreadPoolBuilder::new()
                .num_threads(2)
                .start_handler(move |_| {
                    start_count.fetch_add(1, Ordering::SeqCst);
                })
                .exit_handler(move |_| {
                    exit_count.fetch_add(1, Ordering::SeqCst);
                }),
        );
        assert_eq!(result.len(), 200);
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(exited.load(Ordering::SeqCst), 2);
    }
}
