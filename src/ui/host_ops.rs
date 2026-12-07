use std::sync::{Arc, Mutex};

use gpui::Context;

use gpui_component::notification::Notification;

async fn off_thread<T, F>(f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = smol::channel::bounded(1);
    // The job cannot ride in the spawn closure alone: `Builder::spawn`
    // consumes the closure even when it fails, and the caller has already
    // marked its work pending — only `land` clears that. Parking the job in a
    // slot lets a failed spawn take it back and still produce a result,
    // instead of wedging the caller's pending state for the pane's lifetime.
    let job = Arc::new(Mutex::new(Some(f)));
    let worker_job = Arc::clone(&job);
    let spawned = std::thread::Builder::new()
        .name("tty7-host-op".into())
        .spawn(move || {
            let job = worker_job
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take();
            if let Some(job) = job {
                let _ = tx.send_blocking(job());
            }
        });
    if let Err(e) = spawned {
        // No thread to be had (EAGAIN and friends). Running the job here is
        // the last resort: the alternative is dropping the result and leaving
        // the caller pending forever. The probe is a bounded walk, so a short
        // stall on the caller's thread is the lesser cost.
        log::warn!("could not start a host-op thread: {e}; running the job inline");
        let job = job
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        return job.map(|job| job());
    }
    rx.recv().await.ok()
}

pub struct HostOps;

impl HostOps {
    /// Runs `f` on a thread of its own and hands its result back to the UI
    /// thread through `land`.
    ///
    /// `f` must be the filesystem (or equally blocking) part of the work: it
    /// runs off the UI thread, so nothing that touches the disk belongs on
    /// the caller's side of this call.
    ///
    /// `land` is the caller's only completion path, and `run` keeps it that
    /// way: if the OS refuses to start the worker thread, `f` runs inline
    /// instead (see [`off_thread`]). Callers may therefore keep pending
    /// bookkeeping in `land` — a flag set before calling `run` cannot be left
    /// dangling by a spawn failure.
    ///
    /// This executor is sized for low-frequency probes — the only caller is
    /// the `.git` repo-root walk. Each call spawns a thread that ends with the
    /// job. A caller that fires often must build its own bounded executor
    /// rather than spawn without a bound.
    pub fn run<T, E, F, L>(cx: &mut Context<E>, f: F, land: L)
    where
        E: 'static,
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
        L: FnOnce(&mut E, T, &mut Context<E>) + 'static,
    {
        cx.spawn(async move |this, cx| {
            let Some(out) = off_thread(f).await else {
                // Only reachable when the worker died before delivering (a
                // panic inside `f`): there is no value to hand `land`. Log it
                // so a caller whose pending flag stays set is traceable.
                log::warn!("host-op worker ended without a result");
                return;
            };
            let _ = this.update(cx, |view, cx| land(view, out, cx));
        })
        .detach();
    }
}

/// A failure worded as one sentence — "Could not open a terminal: <why>" —
/// as an error toast: what failed as the title, why under it.
///
/// The templates end in their `{error}`, after a colon or a dash, and some
/// of them are also shown whole elsewhere (the home screen keeps the start-up
/// one on screen), so the split is made here on the formatted text rather
/// than by giving every language a second, error-less copy of each. When the
/// reason is not at the end the sentence is left whole.
pub fn failure(sentence: String, error: &impl std::fmt::Display) -> Notification {
    let reason = error.to_string();
    match split_reason(&sentence, &reason) {
        Some(title) if !title.is_empty() => Notification::error(reason).title(title),
        _ => Notification::error(sentence),
    }
}

fn split_reason<'a>(sentence: &'a str, reason: &str) -> Option<&'a str> {
    if reason.is_empty() {
        return None;
    }
    let head = sentence.trim_end().strip_suffix(reason.trim_end())?;
    Some(head.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '—' | '-')))
}

#[cfg(test)]
mod failure_tests {
    use super::split_reason;

    #[test]
    fn the_reason_comes_off_the_end_with_its_separator() {
        assert_eq!(
            split_reason("Could not open a terminal: no pty", "no pty"),
            Some("Could not open a terminal")
        );
        assert_eq!(
            split_reason("Couldn't forward :3000 — refused", "refused"),
            Some("Couldn't forward :3000")
        );
        assert_eq!(
            split_reason("无法打开终端：no pty", "no pty"),
            Some("无法打开终端")
        );
        assert_eq!(
            split_reason("无法转发 :80——refused", "refused"),
            Some("无法转发 :80")
        );
    }

    #[test]
    fn a_reason_mid_sentence_leaves_it_whole() {
        assert_eq!(split_reason("x failed: boom, retrying", "boom"), None);
        assert_eq!(split_reason("anything", ""), None);
    }
}
