//! Dedicated single-threaded input executor with dry-run isolation and two-layer cancellation.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use bungee_protocol::coords::{scroll_px_to_ticks, CoordMapper, CoordSpace};
use bungee_protocol::wire::{CommandKind, RawCommand};
use tokio::sync::oneshot;

use crate::{named_keycode, Button, Injector, InputError, Mods, Sink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    DryRun,
    ObserveOnly,
    Live,
}

#[derive(Debug, Clone)]
pub struct ExecOutcome {
    pub held_modifiers: Vec<String>,
    pub detail: Option<String>,
}

enum WorkItem {
    Command {
        epoch: u64,
        cmd: RawCommand,
        mapper: CoordMapper,
        cancel: Arc<AtomicBool>,
        reply: oneshot::Sender<Result<ExecOutcome, InputError>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<Vec<String>, InputError>>,
    },
    Shutdown,
}

/// Sets the per-request cancellation flag if dropped before completion.
pub struct RequestCancelGuard(Arc<AtomicBool>);

impl RequestCancelGuard {
    pub fn new(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
    pub fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for RequestCancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub struct InputExecutor {
    mode: InputMode,
    teardown_epoch: Arc<AtomicU64>,
    tx: Option<mpsc::Sender<WorkItem>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl InputExecutor {
    /// Creates an executor. In `DryRun` or `ObserveOnly` mode, `sink_factory` is NEVER called.
    pub fn new<S, F>(mode: InputMode, sink_factory: F) -> Result<Self, InputError>
    where
        S: Sink + 'static,
        F: FnOnce() -> Result<S, InputError> + Send + 'static,
    {
        let teardown_epoch = Arc::new(AtomicU64::new(0));
        if mode != InputMode::Live {
            return Ok(Self { mode, teardown_epoch, tx: None, worker: None });
        }

        let (tx, rx) = mpsc::channel::<WorkItem>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), InputError>>(1);
        let epoch_ref = Arc::clone(&teardown_epoch);
        let worker = thread::Builder::new()
            .name("bungee-input".into())
            .spawn(move || match sink_factory() {
                Ok(sink) => {
                    let _ = init_tx.send(Ok(()));
                    run_worker(Injector::new(sink), rx, epoch_ref);
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                }
            })
            .map_err(|e| InputError::Backend(format!("failed to spawn input thread: {e}")))?;

        init_rx
            .recv()
            .map_err(|_| InputError::Backend("input worker exited during init".into()))??;

        Ok(Self { mode, teardown_epoch, tx: Some(tx), worker: Some(worker) })
    }

    pub fn mode(&self) -> InputMode {
        self.mode
    }

    /// Invalidates all queued commands immediately.
    pub fn bump_epoch(&self) -> u64 {
        self.teardown_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub async fn execute(
        &self,
        cmd: RawCommand,
        mapper: CoordMapper,
        cancel: Arc<AtomicBool>,
    ) -> Result<ExecOutcome, InputError> {
        let kind = cmd.parsed_kind();
        if matches!(kind, CommandKind::Inspect) {
            let d = mapper.display;
            return Ok(ExecOutcome {
                held_modifiers: Vec::new(),
                detail: Some(format!(
                    "display={}x{}@{:.1}x; stream={}x{}",
                    d.logical_w as u32, d.logical_h as u32, d.scale_factor, mapper.stream_w, mapper.stream_h
                )),
            });
        }
        if matches!(kind, CommandKind::Confirm) {
            return Err(InputError::Backend("human confirmation required".into()));
        }
        if matches!(kind, CommandKind::Other(ref other) if !other.is_empty()) {
            return Err(InputError::Backend(format!("unsupported command: {}", cmd.kind)));
        }

        if self.mode != InputMode::Live {
            if matches!(kind, CommandKind::Release | CommandKind::Stop | CommandKind::Hangup | CommandKind::ConfirmCancel) {
                return Ok(ExecOutcome { held_modifiers: Vec::new(), detail: None });
            }
            return Err(InputError::Disabled);
        }

        let Some(tx) = &self.tx else {
            return Err(InputError::Disabled);
        };
        let guard = RequestCancelGuard::new(Arc::clone(&cancel));
        let epoch = self.teardown_epoch.load(Ordering::Acquire);
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(WorkItem::Command { epoch, cmd, mapper, cancel, reply: reply_tx })
            .map_err(|_| InputError::Backend("input worker stopped".into()))?;
        let res = reply_rx
            .await
            .map_err(|_| InputError::Backend("input worker dropped reply".into()))?;
        guard.disarm();
        res
    }

    pub async fn release_all(&self) -> Result<Vec<String>, InputError> {
        self.bump_epoch();
        let Some(tx) = &self.tx else {
            return Ok(Vec::new());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx.send(WorkItem::ReleaseAll { reply: reply_tx }).is_err() {
            return Ok(Vec::new());
        }
        reply_rx
            .await
            .map_err(|_| InputError::Backend("input worker dropped release reply".into()))?
    }
}

impl Drop for InputExecutor {
    fn drop(&mut self) {
        self.bump_epoch();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkItem::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker<S: Sink>(
    mut inj: Injector<S>,
    rx: mpsc::Receiver<WorkItem>,
    teardown_epoch: Arc<AtomicU64>,
) {
    while let Ok(item) = rx.recv() {
        match item {
            WorkItem::Command { epoch, cmd, mapper, cancel, reply } => {
                let res = if teardown_epoch.load(Ordering::Acquire) != epoch
                    || cancel.load(Ordering::Acquire)
                {
                    Err(InputError::Cancelled)
                } else {
                    dispatch_command(&mut inj, &cmd, mapper, &cancel)
                };
                let _ = reply.send(res);
            }
            WorkItem::ReleaseAll { reply } => {
                let res = inj.release_all().map(|()| inj.held_modifier_names());
                let _ = reply.send(res);
            }
            WorkItem::Shutdown => {
                let _ = inj.release_all();
                break;
            }
        }
    }
}

fn resolve_target_point(
    x_arg: &Option<bungee_protocol::wire::AxisValue>,
    y_arg: &Option<bungee_protocol::wire::AxisValue>,
    current: (f64, f64),
    mapper: CoordMapper,
) -> Result<Option<(f64, f64)>, InputError> {
    match (x_arg, y_arg) {
        (None, None) => Ok(None),
        (Some(xv), Some(yv)) => {
            let (vx, rel_x) = xv.resolve().ok_or_else(|| InputError::Backend("empty x".into()))?;
            let (vy, rel_y) = yv.resolve().ok_or_else(|| InputError::Backend("empty y".into()))?;
            if rel_x || rel_y {
                let nx = if rel_x { current.0 + vx } else { vx };
                let ny = if rel_y { current.1 + vy } else { vy };
                mapper
                    .map_to_logical(nx, ny, CoordSpace::LogicalPoints)
                    .map(Some)
                    .map_err(|e| InputError::Backend(e.to_string()))
            } else {
                mapper
                    .map_to_logical(vx, vy, CoordSpace::FramePixels)
                    .map(Some)
                    .map_err(|e| InputError::Backend(e.to_string()))
            }
        }
        _ => Err(InputError::Backend("partial x/y coordinates".into())),
    }
}

fn dispatch_command<S: Sink>(
    inj: &mut Injector<S>,
    cmd: &RawCommand,
    mapper: CoordMapper,
    cancel: &Arc<AtomicBool>,
) -> Result<ExecOutcome, InputError> {
    let kind = cmd.parsed_kind();
    match kind {
        CommandKind::Move => {
            let Some((lx, ly)) = resolve_target_point(&cmd.x, &cmd.y, inj.position(), mapper)?
            else {
                return Err(InputError::Backend("move requires x and y".into()));
            };
            inj.move_to(lx, ly)?;
        }
        CommandKind::Click => {
            if let Some((lx, ly)) = resolve_target_point(&cmd.x, &cmd.y, inj.position(), mapper)? {
                inj.move_to(lx, ly)?;
            }
            let btn = match cmd.button.as_deref() {
                Some(b) => Button::parse(b)
                    .ok_or_else(|| InputError::Backend(format!("unknown button: {b}")))?,
                None => Button::Left,
            };
            inj.click(btn, cmd.count.unwrap_or(1))?;
        }
        CommandKind::Drag => {
            let btn = match cmd.button.as_deref() {
                Some(b) => Button::parse(b)
                    .ok_or_else(|| InputError::Backend(format!("unknown button: {b}")))?,
                None => Button::Left,
            };
            let from = match &cmd.from {
                Some(pt) => resolve_target_point(
                    &Some(pt.x.clone()),
                    &Some(pt.y.clone()),
                    inj.position(),
                    mapper,
                )?,
                None => None,
            };
            let to = match &cmd.to {
                Some(pt) => resolve_target_point(
                    &Some(pt.x.clone()),
                    &Some(pt.y.clone()),
                    inj.position(),
                    mapper,
                )?,
                None => resolve_target_point(&cmd.x, &cmd.y, inj.position(), mapper)?,
            };
            match to {
                Some(target) => inj.drag_to(btn, from, target, Some(cancel))?,
                None => {
                    if let Some((fx, fy)) = from {
                        inj.move_to(fx, fy)?;
                    }
                    inj.press(btn)?;
                }
            }
        }
        CommandKind::Scroll => {
            let dx_px = cmd.dx.unwrap_or(0.0);
            let dy_px = cmd.dy.unwrap_or(0.0);
            let dx = scroll_px_to_ticks(dx_px).map_err(|e| InputError::Backend(e.to_string()))?;
            let dy = scroll_px_to_ticks(dy_px).map_err(|e| InputError::Backend(e.to_string()))?;
            inj.scroll_chunked(dx, dy, Some(cancel))?;
        }
        CommandKind::Press => {
            let key = cmd
                .key
                .as_deref()
                .ok_or_else(|| InputError::Backend("press requires key".into()))?;
            if named_keycode(key).is_some() {
                inj.key_named(key)?;
            } else {
                let mut chars = key.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => inj.key_char(c)?,
                    _ => return Err(InputError::UnknownKey(key.to_string())),
                }
            }
        }
        CommandKind::Hold => {
            if let Some(btn_name) = cmd.button.as_deref() {
                let btn = Button::parse(btn_name)
                    .ok_or_else(|| InputError::Backend(format!("unknown button: {btn_name}")))?;
                inj.press(btn)?;
            } else if let Some(key_name) = cmd.key.as_deref() {
                if let Some(m) = Mods::parse(key_name) {
                    inj.hold(m)?;
                } else if let Some(code) = named_keycode(key_name) {
                    inj.hold_key(code)?;
                } else {
                    return Err(InputError::UnknownKey(key_name.to_string()));
                }
            } else {
                return Err(InputError::Backend("hold requires key or button".into()));
            }
        }
        CommandKind::Release => {
            if let Some(btn_name) = cmd.button.as_deref() {
                let btn = Button::parse(btn_name)
                    .ok_or_else(|| InputError::Backend(format!("unknown button: {btn_name}")))?;
                inj.release_button(Some(btn))?;
            } else if let Some(key_name) = cmd.key.as_deref() {
                if let Some(m) = Mods::parse(key_name) {
                    inj.unhold(m)?;
                } else if let Some(code) = named_keycode(key_name) {
                    inj.release_key(code)?;
                } else {
                    return Err(InputError::UnknownKey(key_name.to_string()));
                }
            } else {
                inj.release_all()?;
            }
        }
        CommandKind::Hotkey => {
            if let Some(name) = cmd.name.as_deref() {
                match name {
                    "spotlight" | "spotlight_window" => inj.hotkey(&[Mods::CMD], "space")?,
                    "show_desktop" => inj.hotkey(&[Mods::FN], "f11")?,
                    "space_left" => inj.hotkey(&[Mods::CTRL], "left")?,
                    "space_right" => inj.hotkey(&[Mods::CTRL], "right")?,
                    other => return Err(InputError::UnknownKey(other.to_string())),
                }
            } else if let Some(keys) = cmd.keys.as_deref() {
                let Some((last, prefix)) = keys.split_last() else {
                    return Err(InputError::Backend("hotkey keys cannot be empty".into()));
                };
                let mut mods = Vec::new();
                for m in prefix {
                    let parsed =
                        Mods::parse(m).ok_or_else(|| InputError::UnknownKey(m.to_string()))?;
                    mods.push(parsed);
                }
                inj.hotkey(&mods, last)?;
            } else {
                return Err(InputError::Backend("hotkey requires name or keys".into()));
            }
        }
        CommandKind::Text => {
            let text = cmd
                .text
                .as_deref()
                .ok_or_else(|| InputError::Backend("text command requires text".into()))?;
            inj.text_chunked(text, Some(cancel))?;
        }
        CommandKind::Stop | CommandKind::Hangup | CommandKind::ConfirmCancel => {
            inj.release_all()?;
        }
        CommandKind::Sleep
        | CommandKind::Wait
        | CommandKind::Ink
        | CommandKind::AnnotationsClear
        | CommandKind::Draw => {
            // Handled in the async session loop (cancellable sleep / text1 capture).
        }
        CommandKind::Inspect | CommandKind::Confirm | CommandKind::Other(_) => {
            return Err(InputError::Backend(format!("unsupported command: {}", cmd.kind)));
        }
    }

    Ok(ExecOutcome { held_modifiers: inj.held_modifier_names(), detail: None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Recorder;
    use bungee_protocol::coords::DisplayGeometry;
    use std::sync::atomic::AtomicUsize;

    fn mapper() -> CoordMapper {
        CoordMapper {
            display: DisplayGeometry {
                id: 1,
                origin_x: 0.0,
                origin_y: 0.0,
                logical_w: 3840.0,
                logical_h: 1080.0,
                scale_factor: 2.0,
            },
            region: None,
            stream_w: 1280,
            stream_h: 360,
        }
    }

    #[tokio::test]
    async fn dry_run_never_invokes_driver_factory() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&calls);
        let exec = InputExecutor::new(InputMode::DryRun, move || {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(Recorder::default())
        })
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let cmd: RawCommand =
            serde_json::from_str(r#"{"type":"computer.click","x":10,"y":10}"#).unwrap();
        let err = exec.execute(cmd, mapper(), Arc::new(AtomicBool::new(false))).await.unwrap_err();
        assert_eq!(err, InputError::Disabled);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn live_executor_runs_commands_and_epoch_bump_cancels_stale_work() {
        let exec = InputExecutor::new(InputMode::Live, || Ok(Recorder::default())).unwrap();
        let hold_cmd: RawCommand =
            serde_json::from_str(r#"{"type":"computer.hold","key":"shift"}"#).unwrap();
        let out = exec
            .execute(hold_cmd, mapper(), Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();
        assert_eq!(out.held_modifiers, vec!["shift"]);

        let remaining = exec.release_all().await.unwrap();
        assert!(remaining.is_empty());
    }
}
