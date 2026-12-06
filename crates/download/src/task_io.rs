//! Rust port of ODM's `internal/download/task_io.go` — worker loop,
//! `download_chunk` (retry/backoff), `fetch_and_write`/`fetch_whole`/`copy_stream`.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use transport::{self, StatusError};

use crate::chunkqueue::Chunk;
use crate::csha256::FastSha256;
use crate::engine::Engine;
use crate::task::{is_permanent, status_err, Ctx, Error, Task, TaskState};

/// A rate-limit wait must abort on ^C (Go's `WaitN(ctx, …)`); without the ctx
/// in the select, a low `--limit-rate` could stall shutdown until refill.
async fn rate_acquire(lim: &ratelimit::Limiter, n: i64, ctx: &Ctx) -> Result<(), Error> {
    tokio::select! {
        r = lim.acquire_async(n) => r.map_err(Error::msg),
        _ = ctx.wait() => Err(Error::msg("cancelled during rate-limit wait")),
    }
}

/// `hex_encode` — sha256 → lowercase hex (matches Go hex.EncodeToString).
fn hex_encode(h: FastSha256) -> String {
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

struct ChunkTimer(Option<tokio::task::JoinHandle<()>>);

impl ChunkTimer {
    fn abort(&self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

impl Task {
    /// `worker` pulls chunks from the given engine's queue and downloads
    /// them with retry on transient failures.
    pub async fn worker(self: &Arc<Self>, ctx: Ctx, eng: Engine) {
        loop {
            // Graceful drain (AdjustConns reduction).
            if self.retire_if_above_target() {
                return;
            }
            self.pause_gate(&ctx).await;
            if ctx.is_cancelled() {
                return;
            }
            let Some(c) = eng.next() else { return };
            if let Err(e) = self.download_chunk(&ctx, &eng, c).await {
                if ctx.is_cancelled() {
                    self.errors.fetch_add(1, Ordering::SeqCst);
                    self.persist_control();
                    return;
                }
                if is_permanent(&e) {
                    self.errors.fetch_add(1, Ordering::SeqCst);
                    self.set_state(TaskState::Error);
                    self.logf(
                        "error",
                        format!(
                            "chunk {} (off {}) failed permanently: {}",
                            c.index, c.start, e
                        ),
                    );
                    return;
                }
                if eng.requeue(c, self.opts_retry()) {
                    self.logf(
                        "warn",
                        format!(
                            "chunk {} (off {}) failed, requeued for retry: {}",
                            c.index, c.start, e
                        ),
                    );
                    continue;
                }
                self.errors.fetch_add(1, Ordering::SeqCst);
                self.set_state(TaskState::Error);
                self.logf(
                    "error",
                    format!(
                        "chunk {} (off {}) failed permanently: {}",
                        c.index, c.start, e
                    ),
                );
                return;
            }
            eng.mark_done(c);
            if let Some(sink) = self.sink_snapshot() {
                sink(self.snapshot());
            }
            if self.checkpoint() {
                self.persist_control();
            }
        }
    }

    fn opts_retry(&self) -> i32 {
        self.opts.lock().unwrap().retry
    }

    /// `retire_if_above_target` — CAS drain on AdjustConns reduction.
    fn retire_if_above_target(&self) -> bool {
        loop {
            let live = self.conns.load(Ordering::SeqCst);
            let target = self.conn_target.load(Ordering::SeqCst);
            if live <= target {
                return false;
            }
            if self
                .conns
                .compare_exchange(live, live - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    /// `throttle_ok` — restore the configured rate after the global cooldown.
    pub fn throttle_ok(&self) {
        self.lim.throttle_ok();
    }

    /// `chunk_timeout_ctx` — spawn a canceller (Go: context.WithTimeout).
    /// Derives a CHILD ctx: on timeout we cancel only this chunk. Cancelling
    /// the shared task ctx here would kill every worker (one slow chunk).
    fn chunk_timeout_ctx(&self, ctx: &Ctx) -> (Ctx, ChunkTimer) {
        let opts = self.options();
        let tmo = opts.timeout;
        let disabled = opts.disable_timeout;
        drop(opts);
        let tmo = if tmo.is_zero() {
            Duration::from_secs(300)
        } else {
            tmo * 10
        };
        let child = Ctx::with_parent(ctx);
        let timer = if disabled {
            ChunkTimer(None)
        } else {
            ChunkTimer(Some(tokio::spawn({
                let c = child.clone();
                async move {
                    tokio::time::sleep(tmo).await;
                    c.cancel();
                }
            })))
        };
        (child, timer)
    }

    /// `download_chunk` — fetch + write one chunk with per-attempt retry.
    async fn download_chunk(&self, ctx: &Ctx, eng: &Engine, c: Chunk) -> Result<(), Error> {
        let retry = self.opts_retry();
        let mut last_err = Error::msg("no error");
        for attempt in 0..(retry + 1) {
            if attempt > 0 {
                self.set_state(TaskState::Retrying);
                self.retries.fetch_add(1, Ordering::SeqCst);
                // Exponential backoff, capped at 30s (Go: RetryWait << min(attempt,30)).
                let rw = self.opts.lock().unwrap().retry_wait;
                let shift = (attempt as u32).min(30);
                let wait_nanos = rw.as_nanos() << shift;
                let wait = if rw > Duration::ZERO
                    && (wait_nanos > Duration::from_secs(30).as_nanos() || wait_nanos == 0)
                {
                    Duration::from_secs(30)
                } else {
                    Duration::from_nanos(wait_nanos as u64)
                };
                tokio::select! {
                    _ = ctx.wait() => return Err(Error::msg("context canceled")),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            self.set_state(TaskState::Active);
            let mut h = FastSha256::new();
            let mut attempt_done: i64 = 0;
            let err = self
                .fetch_and_write(ctx, eng, c, &mut h, &mut attempt_done)
                .await;
            if err.is_none() {
                let sum = hex_encode(h);
                self.store_chunk_hash(eng.abs_start(c.start), sum);
                self.throttle_ok();
                return Ok(());
            }
            let err = err.unwrap();
            if ctx.is_cancelled() {
                return Err(Error::msg("context canceled"));
            }
            // Roll back this attempt's partial bytes (see Go comment).
            if attempt_done > 0 {
                self.bytes_done.fetch_sub(attempt_done, Ordering::SeqCst);
                if let Some(sink) = self.sink_snapshot() {
                    sink(self.snapshot());
                }
            }
            // 429 → adaptive halving of the global rate.
            if err.status == Some(429) && self.lim.back_off_signal() {
                self.logf(
                    "warn",
                    "server asked to slow down (429) — global rate halved",
                );
            }
            // Permanent failures won't heal — stop trying.
            if is_permanent(&err) {
                return Err(err);
            }
            last_err = err;
            self.logf(
                "warn",
                format!("chunk {} attempt {}: {}", c.index, attempt, last_err),
            );
        }
        Err(last_err)
    }

    /// `fetch_and_write` — a single ranged GET; copies the body to disk.
    async fn fetch_and_write(
        &self,
        ctx: &Ctx,
        eng: &Engine,
        c: Chunk,
        h: &mut FastSha256,
        attempt_done: &mut i64,
    ) -> Option<Error> {
        let (chunk_ctx, timer) = self.chunk_timeout_ctx(ctx);

        let (final_url, total_size, single_stream) = {
            let probe = self.probe.lock().unwrap();
            match probe.as_ref() {
                Some(pr) => (pr.final_url.clone(), pr.total_size, pr.single_stream),
                None => return Some(Error::msg("no probe result")),
            }
        };

        // Sizeless single-stream chunk: plain GET, no Range.
        if total_size < 0 || (single_stream && c.start == 0 && c.index == 0) {
            let r = self
                .fetch_whole(&chunk_ctx, &final_url, h, attempt_done)
                .await;
            timer.abort();
            return r;
        }

        // Absolute offsets: region2 starts at base.
        let abs_start = eng.abs_start(c.start);
        let abs_end = if c.end >= 0 { eng.abs_start(c.end) } else { -1 };

        // Mirror rotation: each chunk takes the next URL in the mirror list
        // (round-robin). The primary stays in the rotation (slot 0).
        let mut url = final_url.clone();
        let mut from_mirror = false;
        let mirrors = self.opts.lock().unwrap().mirrors.clone();
        if !mirrors.is_empty() {
            let i =
                (self.mirror_idx.fetch_add(1, Ordering::SeqCst) + 1) as usize % (mirrors.len() + 1);
            if i > 0 {
                url = mirrors[i - 1].clone();
                // Mirrors get no If-Range.
                from_mirror = true;
                self.logf("info", format!("chunk {} from mirror {}", c.index, url));
            }
        }

        let resume_etag = if from_mirror {
            String::new()
        } else {
            self.resume_etag.lock().unwrap().clone()
        };
        // Bind the chunk ctx to the ranged GET: a timeout aborts only this
        // chunk's request (the shared task ctx stays alive for other workers).
        let resp = tokio::select! {
            _ = chunk_ctx.wait() => {
                timer.abort();
                return Some(Error::msg("chunk timed out"));
            }
            r = eng.client().get_range(&url, abs_start, abs_end, &resume_etag) => match r {
                Ok(r) => r,
                Err(e) => {
                    timer.abort();
                    return Some(match e {
                        transport::GetRangeError::Status(se) => Error::from(se),
                        transport::GetRangeError::Transport(m) => Error::msg(m),
                    })
                }
            }
        };
        let status = resp.status().as_u16();
        if status != 206 {
            if status == 200 && resume_etag.is_empty() {
                // A server that ignores Range answers with the whole body.
                // Skip the bytes before this chunk and stream just the
                // requested span at the same absolute offset. Cost: the file
                // is re-read from byte 0 once per chunk (rare fallback).
                self.logf(
                    "warn",
                    format!(
                        "server ignored Range at offset {abs_start}; using whole-body fallback"
                    ),
                );
                let want = if abs_end >= 0 {
                    abs_end - abs_start + 1
                } else {
                    i64::MAX
                };
                let stream_ctx = chunk_ctx.clone();
                let aligned = futures_util::stream::unfold(
                    (resp.bytes_stream(), None::<Bytes>, 0i64, 0i64),
                    move |(mut stream, mut pending, mut skipped, mut produced)| {
                        let ctx = stream_ctx.clone();
                        async move {
                            loop {
                                if produced >= want || ctx.is_cancelled() {
                                    return None;
                                }
                                let b = match pending.take() {
                                    Some(b) => b,
                                    None => {
                                        let item = tokio::select! {
                                            _ = ctx.wait() => None,
                                            item = stream.next() => item,
                                        };
                                        match item {
                                            Some(Ok(b)) => b,
                                            Some(Err(e)) => {
                                                return Some((
                                                    Err(e),
                                                    (stream, pending, skipped, produced),
                                                ))
                                            }
                                            None => return None,
                                        }
                                    }
                                };
                                if skipped < abs_start {
                                    let take = (abs_start - skipped).min(b.len() as i64) as usize;
                                    skipped += take as i64;
                                    if take < b.len() {
                                        pending = Some(b.slice(take..));
                                    }
                                    continue;
                                }
                                // Narrowing i64→usize truncates 4 GiB spans
                                // to 0 on 32-bit; treat overflow as "use all".
                                let take = usize::try_from(want - produced)
                                    .map_or(b.len(), |r| b.len().min(r));
                                produced += take as i64;
                                if take < b.len() {
                                    pending = Some(b.slice(take..));
                                }
                                return Some((
                                    Ok(b.slice(..take)),
                                    (stream, pending, skipped, produced),
                                ));
                            }
                        }
                    },
                );
                let mut off = 0i64;
                let r = self
                    .copy_stream(
                        &chunk_ctx,
                        Box::pin(aligned),
                        eng,
                        c,
                        h,
                        attempt_done,
                        &mut off,
                    )
                    .await;
                timer.abort();
                if let Err(e) = r {
                    return Some(e);
                }
                if chunk_ctx.is_cancelled() {
                    return Some(Error::msg("chunk timed out"));
                }
                if off != want {
                    return Some(
                        StatusError {
                            err: format!("chunk {} short read: got {off} want {want}", c.index),
                            status: 417,
                            permanent: true,
                        }
                        .into(),
                    );
                }
                return None;
            }
            let op = if !resume_etag.is_empty() {
                "resume target changed since last run (If-Range mismatch)"
            } else {
                "server ignored range request"
            };
            timer.abort();
            drop(resp); // close the connection instead of draining a stalled body
            return Some(
                StatusError {
                    err: format!("{op} at offset {abs_start} (status {status})"),
                    status,
                    permanent: true,
                }
                .into(),
            );
        }
        let cr = resp
            .headers()
            .get("Content-Range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !content_range_matches(&cr, abs_start, abs_end, total_size) {
            timer.abort();
            drop(resp);
            return Some(
                StatusError {
                    err: format!(
                        "server sent wrong range for offset {abs_start} (Content-Range {cr:?})"
                    ),
                    status: 417,
                    permanent: true,
                }
                .into(),
            );
        }

        let mut off: i64 = 0;
        let r = self
            .copy_stream(
                &chunk_ctx,
                resp.bytes_stream(),
                eng,
                c,
                h,
                attempt_done,
                &mut off,
            )
            .await;
        timer.abort();
        if let Err(e) = r {
            return Some(e);
        }
        if c.end >= 0 && total_size > 0 && off != (c.end - c.start + 1) {
            let want = c.end - c.start + 1;
            return Some(
                StatusError {
                    err: format!("chunk {} short read: got {off} want {want}", c.index),
                    status: 417,
                    permanent: true,
                }
                .into(),
            );
        }
        None
    }

    /// `fetch_whole` — single-stream GET without Range (fetchAndWrite).
    async fn fetch_whole(
        &self,
        ctx: &Ctx,
        url: &str,
        h: &mut FastSha256,
        attempt_done: &mut i64,
    ) -> Option<Error> {
        let (chunk_ctx, timer) = self.chunk_timeout_ctx(ctx);
        let total_size = self
            .probe
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.total_size)
            .unwrap_or(-1);
        let rb = self.client.new_get_request(url);
        // Bind both the request and the body to the child ctx: a stalled
        // whole-file stream must time out just like a ranged chunk.
        let resp = tokio::select! {
            _ = chunk_ctx.wait() => {
                timer.abort();
                return Some(Error::msg("chunk timed out"));
            }
            r = rb.send() => match r {
                Ok(r) => r,
                Err(e) => {
                    timer.abort();
                    return Some(Error::msg(e.to_string()));
                }
            },
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let _ = resp.bytes().await;
            timer.abort();
            return Some(status_err(format!("GET {url}"), status));
        }
        let mut off: i64 = 0;
        // Go passes base=0 here (fetchWhole ignores the region base).
        let dummy_eng = Engine::new(
            Arc::new(crate::chunkqueue::ChunkQueue::new(0, 0)),
            self.client.clone(),
            0,
        );
        let whole = Chunk {
            index: 0,
            start: 0,
            end: -1,
        };
        let r = self
            .copy_stream(
                &chunk_ctx,
                resp.bytes_stream(),
                &dummy_eng,
                whole,
                h,
                attempt_done,
                &mut off,
            )
            .await;
        timer.abort();
        if let Err(e) = r {
            return Some(e);
        }
        if total_size > 0 && off != total_size {
            return Some(
                StatusError {
                    err: format!("short read: got {off} bytes, want {total_size}"),
                    status: 417,
                    permanent: true,
                }
                .into(),
            );
        }
        None
    }

    /// `copy_stream` — copies the stream to disk with rate limiting + hashing.
    async fn copy_stream(
        &self,
        ctx: &Ctx,
        mut stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
        eng: &Engine,
        c: Chunk,
        h: &mut FastSha256,
        attempt_done: &mut i64,
        off: &mut i64,
    ) -> Result<(), Error> {
        // Capture the file and per-task limiter ONCE. Holding the `disk`
        // mutex across every 8 KiB hyper frame serialised all workers and
        // blocked tokio threads; positioned writes are already non-overlap.
        let disk = self.disk.lock().unwrap().clone();
        let tl = self.task_lim.lock().unwrap().clone();
        // Limiter::unlimited() locks a Mutex; polling it per 8 KiB hyper frame
        // cost two lock acquisitions per frame. Go checks once per 64 KiB Read.
        // Cache it and acquire at the 64 KiB flush instead.
        let lim_off = self.lim.unlimited();
        let tl_off = tl.as_ref().map(|l| l.unlimited()).unwrap_or(true);
        let max_size = self.options().max_size;
        const WRITE_BUF: usize = 64 * 1024; // Go's copyChunkFrom copy buffer
        let mut buf: Vec<u8> = Vec::with_capacity(WRITE_BUF);

        macro_rules! flush_buf {
            () => {{
                if !buf.is_empty() {
                    let n = buf.len() as i64;
                    let end = eng.abs_start(c.start) + *off + n;
                    if max_size > 0 && end > max_size {
                        return Err(status_err(
                            format!("download exceeds maximum size {max_size}"),
                            413,
                        ));
                    }
                    if let Some(d) = disk.as_ref() {
                        d.write_at(&buf, eng.abs_start(c.start) + *off)
                            .map_err(|e| Error::msg(format!("write: {e}")))?;
                    }
                    h.update(&buf);
                    *off += n;
                    *attempt_done += n;
                    self.note_bytes(n);
                    buf.clear();
                }
            }};
        }

        macro_rules! limit_and_flush {
            () => {{
                if !buf.is_empty() {
                    let n = buf.len() as i64;
                    if !lim_off {
                        rate_acquire(&self.lim, n, ctx).await?;
                    }
                    if let Some(tl) = tl.as_ref() {
                        if !tl_off {
                            rate_acquire(tl, n, ctx).await?;
                        }
                    }
                    flush_buf!();
                }
            }};
        }

        // Bind ctx (the per-chunk child) to the body stream too: a stalled
        // mid-stream transfer is aborted for this chunk alone, not the task.
        loop {
            let item = tokio::select! {
                _ = ctx.wait() => return Err(Error::msg("context canceled")),
                item = stream.next() => match item {
                    Some(item) => item,
                    None => break,
                },
            };
            let data = item.map_err(|e| Error::msg(e.to_string()))?;
            if data.is_empty() {
                continue;
            }
            buf.extend_from_slice(&data);
            if buf.len() >= WRITE_BUF {
                limit_and_flush!();
            }
        }
        limit_and_flush!();
        Ok(())
    }

    /// `note_bytes` — adds bytes to progress + rolling-rate measure.
    fn note_bytes(&self, delta: i64) {
        self.bytes_done.fetch_add(delta, Ordering::SeqCst);
        let flushed = {
            let mut rm = self.rm.lock().unwrap();
            let flushed = rm.tick(delta);
            let speed = rm.bps;
            self.speed.store(speed, Ordering::SeqCst);
            flushed
        };
        if flushed {
            if let Some(sink) = self.sink_snapshot() {
                sink(self.snapshot());
            }
        }
    }
}

/// `content_range_matches` — validate the full "bytes S-E/T" response header
/// against the requested span, not just its start offset.
fn content_range_matches(cr: &str, want_start: i64, want_end: i64, total_size: i64) -> bool {
    let Some(rest) = cr.strip_prefix("bytes ") else {
        return false;
    };
    let Some((range, total)) = rest.split_once('/') else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end)) = (start.parse::<i64>(), end.parse::<i64>()) else {
        return false;
    };
    if start != want_start || end < start {
        return false;
    }
    if want_end >= 0 && end != want_end {
        return false;
    }
    if total == "*" {
        return total_size <= 0;
    }
    match total.parse::<i64>() {
        Ok(t) => total_size <= 0 || t == total_size,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csha256::FastSha256;
    use crate::task::{Ctx, TaskOptions};
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;
    use transport::{new_client, ClientConfig, ProbeResult};

    #[test]
    fn content_range_checks_end_and_total() {
        let c = Chunk {
            index: 0,
            start: 10,
            end: 19,
        };
        let ok = |cr: &str| content_range_matches(cr, c.start, c.end, 100);
        assert!(ok("bytes 10-19/100"));
        // A wrong end or total must not be accepted as the requested span.
        assert!(!ok("bytes 10-20/100"));
        assert!(!ok("bytes 10-19/99"));
        assert!(!ok("bytes 10-19/*"));
        assert!(!ok("bytes 9-19/100"));
        assert!(!ok("bytes 19-10/100"));
        assert!(!ok("garbage"));
        assert!(content_range_matches("bytes 10-19/*", c.start, c.end, -1));
    }

    #[tokio::test]
    async fn range_ignoring_server_falls_back_to_whole_body() {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", ln.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in ln.incoming() {
                let Ok(mut s) = s else { break };
                let mut req = [0u8; 4096];
                let _ = std::io::Read::read(&mut s, &mut req);
                let body = b"0123456789abcdef";
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 16\r\n\r\n",
                );
                let _ = s.write_all(body);
            }
        });
        let client = Arc::new(
            new_client(ClientConfig {
                timeout: Duration::from_secs(2),
                ..Default::default()
            })
            .unwrap(),
        );
        let task = Task::new(
            "odm-range".into(),
            &url,
            TaskOptions {
                timeout: Duration::from_secs(2),
                ..Default::default()
            },
            client.clone(),
            Arc::new(ratelimit::new("off").unwrap()),
            None,
        );
        task.set_probe(Some(ProbeResult {
            final_url: url.clone(),
            total_size: 16,
            supports_range: true,
            ..Default::default()
        }));
        let eng = Engine::new(
            Arc::new(crate::chunkqueue::ChunkQueue::new(16, 4)),
            client,
            0,
        );
        let chunk = Chunk {
            index: 1,
            start: 4,
            end: 9,
        };
        let mut h = FastSha256::new();
        let mut n = 0i64;
        let ctx = Ctx::new();
        let err = task
            .fetch_and_write(&ctx, &eng, chunk, &mut h, &mut n)
            .await;
        assert!(err.is_none(), "200 response must fall back, got {err:?}");
        assert_eq!(n, 6);
        let mut want = FastSha256::new();
        want.update(b"456789");
        assert_eq!(hex_encode(h), hex_encode(want));
    }

    #[tokio::test]
    async fn whole_body_fallback_keeps_transport_errors_retryable() {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", ln.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok(mut s) = ln.incoming().next().unwrap() {
                let mut req = [0u8; 4096];
                let _ = std::io::Read::read(&mut s, &mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 16\r\n\r\n",
                );
                let _ = s.write_all(b"01234567");
                // Connection closes with 8 of 16 promised bytes still missing.
            }
        });
        let client = Arc::new(new_client(ClientConfig::default()).unwrap());
        let task = Task::new(
            "odm-trunc".into(),
            &url,
            TaskOptions::default(),
            client.clone(),
            Arc::new(ratelimit::new("off").unwrap()),
            None,
        );
        task.set_probe(Some(ProbeResult {
            final_url: url.clone(),
            total_size: 16,
            supports_range: true,
            ..Default::default()
        }));
        let eng = Engine::new(
            Arc::new(crate::chunkqueue::ChunkQueue::new(16, 4)),
            client,
            0,
        );
        let mut h = FastSha256::new();
        let mut n = 0i64;
        let err = task
            .fetch_and_write(
                &Ctx::new(),
                &eng,
                Chunk {
                    index: 1,
                    start: 4,
                    end: 9,
                },
                &mut h,
                &mut n,
            )
            .await
            .expect("truncated body must be an error");
        assert!(
            !err.permanent,
            "transport failure must stay retryable: {err:?}"
        );
    }

    #[tokio::test]
    async fn rejected_content_range_does_not_wait_for_the_body() {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", ln.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok(mut s) = ln.incoming().next().unwrap() {
                let mut req = [0u8; 4096];
                let _ = std::io::Read::read(&mut s, &mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 99-104/16\r\nContent-Length: 16\r\n\r\n",
                );
                let _ = s.write_all(b"x");
                std::thread::sleep(Duration::from_secs(3));
            }
        });
        let client = Arc::new(new_client(ClientConfig::default()).unwrap());
        let task = Task::new(
            "odm-badcr".into(),
            &url,
            TaskOptions::default(),
            client.clone(),
            Arc::new(ratelimit::new("off").unwrap()),
            None,
        );
        task.set_probe(Some(ProbeResult {
            final_url: url.clone(),
            total_size: 16,
            supports_range: true,
            ..Default::default()
        }));
        let eng = Engine::new(
            Arc::new(crate::chunkqueue::ChunkQueue::new(16, 4)),
            client,
            0,
        );
        let mut h = FastSha256::new();
        let mut n = 0i64;
        let got = tokio::time::timeout(
            Duration::from_secs(1),
            task.fetch_and_write(
                &Ctx::new(),
                &eng,
                Chunk {
                    index: 1,
                    start: 4,
                    end: 9,
                },
                &mut h,
                &mut n,
            ),
        )
        .await;
        assert!(
            got.is_ok(),
            "rejected Content-Range must not drain a stalled body"
        );
        assert!(got.unwrap().unwrap().permanent);
    }

    #[tokio::test]
    async fn fetch_whole_honours_chunk_timeout() {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", ln.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok(mut s) = ln.incoming().next().unwrap() {
                let mut req = [0u8; 4096];
                let _ = std::io::Read::read(&mut s, &mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1024\r\n\r\n",
                );
                let _ = s.write_all(b"x");
                std::thread::sleep(Duration::from_secs(5));
            }
        });
        let client = new_client(ClientConfig {
            timeout: Duration::from_millis(200),
            ..Default::default()
        })
        .unwrap();
        let task = Task::new(
            "odm-test".into(),
            &url,
            TaskOptions {
                timeout: Duration::from_millis(100),
                ..Default::default()
            },
            Arc::new(client),
            Arc::new(ratelimit::new("off").unwrap()),
            None,
        );
        task.set_probe(Some(ProbeResult {
            final_url: url.clone(),
            total_size: 1024,
            single_stream: true,
            supports_range: false,
            ..Default::default()
        }));
        let mut h = FastSha256::new();
        let mut n = 0i64;
        let ctx = Ctx::new();
        let got = tokio::time::timeout(
            Duration::from_secs(4),
            task.fetch_whole(&ctx, &url, &mut h, &mut n),
        )
        .await;
        assert!(
            got.is_ok(),
            "fetch_whole must stop on the per-chunk timeout"
        );
        let err = got.unwrap().expect("a stalled body must be an error");
        assert_eq!(err.msg, "context canceled");
    }
}
