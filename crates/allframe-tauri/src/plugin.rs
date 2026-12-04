//! Tauri 2.x plugin builder

use std::collections::HashMap;
use std::sync::Arc;

use allframe_core::router::{Router, StreamReceiver};
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::{Emitter, Manager, Runtime};
use tokio::sync::Mutex;

use crate::error::TauriServerError;
use crate::server::TauriServer;
use crate::types::{CallResponse, HandlerInfo, StreamStartResponse};

/// The plugin identifier used for Tauri 2 ACL resolution and IPC routing.
///
/// This **must** match the identifier that `tauri_plugin::Builder` in `build.rs`
/// derives from the crate name (`allframe-tauri`). A mismatch causes:
///
/// ```text
/// allframe.allframe_call not allowed. Plugin not found
/// ```
///
/// Frontend invocations use this identifier:
///
/// ```typescript
/// invoke("plugin:allframe-tauri|allframe_call", { handler: "greet", args: {} });
/// ```
pub const PLUGIN_NAME: &str = "allframe-tauri";

/// Format a stream event name for a given handler and stream ID.
///
/// Returns `allframe-tauri:stream:{handler}:{stream_id}`.
pub(crate) fn stream_event(handler: &str, stream_id: &str) -> String {
    format!("{PLUGIN_NAME}:stream:{handler}:{stream_id}")
}

/// Format a boot-progress event name.
///
/// Returns `allframe-tauri:boot-progress`.
pub(crate) fn boot_progress_event() -> String {
    format!("{PLUGIN_NAME}:boot-progress")
}

/// Managed state for tracking active streams (for cancellation).
pub(crate) struct ActiveStreams {
    /// Maps stream_id -> JoinHandle abort handle
    handles: Mutex<HashMap<String, tokio::task::AbortHandle>>,
}

impl ActiveStreams {
    pub(crate) fn new() -> Self {
        Self {
            handles: Mutex::new(HashMap::new()),
        }
    }

    /// Resolve the stream id, start the stream task with it and register the
    /// task's abort handle.
    ///
    /// The lock is held from resolution through registration, so the duplicate
    /// check is atomic and the task's own removal on exit runs after the insert.
    pub(crate) async fn start<F>(
        &self,
        requested: Option<String>,
        spawn: F,
    ) -> Result<String, TauriServerError>
    where
        F: FnOnce(String) -> Result<tokio::task::JoinHandle<()>, TauriServerError>,
    {
        let mut handles = self.handles.lock().await;
        let stream_id = resolve_stream_id(requested, &handles)?;
        let task = spawn(stream_id.clone())?;
        handles.insert(stream_id.clone(), task.abort_handle());
        Ok(stream_id)
    }
}

/// Pick the id a stream's events are named with.
///
/// `None` mints a uuid. A client-supplied id is the one the client already
/// subscribed under, so it must not be able to change the event name (`:` or
/// `/` would) and must not collide with a stream that is still running.
pub(crate) fn resolve_stream_id<V>(
    requested: Option<String>,
    active: &HashMap<String, V>,
) -> Result<String, TauriServerError> {
    let Some(id) = requested else {
        return Ok(uuid::Uuid::new_v4().to_string());
    };
    let valid_chars = id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if id.is_empty() || id.len() > MAX_STREAM_ID_LEN || !valid_chars {
        return Err(TauriServerError::ExecutionFailed(format!(
            "Invalid stream id {id:?}: expected 1-{MAX_STREAM_ID_LEN} characters from [A-Za-z0-9_-]"
        )));
    }
    if active.contains_key(&id) {
        return Err(TauriServerError::ExecutionFailed(format!(
            "Stream id already in use: {id}"
        )));
    }
    Ok(id)
}

const MAX_STREAM_ID_LEN: usize = 128;

/// List all registered AllFrame handlers.
#[tauri::command]
pub(crate) async fn allframe_list(
    server: tauri::State<'_, TauriServer>,
) -> Result<Vec<HandlerInfo>, TauriServerError> {
    Ok(server.list_handlers().to_vec())
}

/// Call a handler by name with JSON arguments.
#[tauri::command]
pub(crate) async fn allframe_call(
    handler: String,
    args: serde_json::Value,
    server: tauri::State<'_, TauriServer>,
) -> Result<CallResponse, TauriServerError> {
    let args_str = args.to_string();
    server.call_handler(&handler, &args_str).await
}

/// Start a streaming handler. Returns the stream_id.
/// Stream items are emitted as Tauri events:
/// - `allframe-tauri:stream:{handler}:{stream_id}` — each item
/// - `allframe-tauri:stream:{handler}:{stream_id}:complete` — final result
/// - `allframe-tauri:stream:{handler}:{stream_id}:error` — handler error
///
/// Tauri does not buffer events, so a client that subscribes only after this
/// returns misses everything a fast handler emits. To avoid that, the client
/// picks `stream_id` (`streamId` in JS), subscribes under it, then invokes.
/// With `None` the server mints a uuid.
#[tauri::command]
pub(crate) async fn allframe_stream<R: Runtime>(
    handler: String,
    args: serde_json::Value,
    stream_id: Option<String>,
    app: tauri::AppHandle<R>,
    server: tauri::State<'_, TauriServer>,
    active: tauri::State<'_, Arc<ActiveStreams>>,
) -> Result<StreamStartResponse, TauriServerError> {
    let args_str = args.to_string();
    let active_inner: Arc<ActiveStreams> = (*active).clone();

    let stream_id = active
        .start(stream_id, |sid| {
            let (rx, join_handle) = server.call_streaming_handler(&handler, &args_str)?;
            Ok(spawn_stream_forwarder(
                app,
                handler,
                sid,
                rx,
                join_handle,
                active_inner,
            ))
        })
        .await?;

    Ok(StreamStartResponse { stream_id })
}

/// Forward a running handler's items and outcome as events, then drop the
/// stream from `active`.
fn spawn_stream_forwarder<R: Runtime>(
    app_clone: tauri::AppHandle<R>,
    handler_name: String,
    sid: String,
    mut rx: StreamReceiver,
    join_handle: tokio::task::JoinHandle<Result<CallResponse, TauriServerError>>,
    active_inner: Arc<ActiveStreams>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let event_base = stream_event(&handler_name, &sid);

        // Forward stream items as events
        while let Some(item) = rx.recv().await {
            let _ = app_clone.emit(&event_base, &item);
        }

        // Wait for the handler to complete and emit final event
        match join_handle.await {
            Ok(Ok(response)) => {
                let _ = app_clone.emit(&format!("{event_base}:complete"), &response.result);
            }
            Ok(Err(e)) => {
                let _ = app_clone.emit(&format!("{event_base}:error"), &e.to_string());
            }
            Err(e) => {
                let _ = app_clone.emit(
                    &format!("{event_base}:error"),
                    &format!("Handler task panicked: {e}"),
                );
            }
        }

        // Cleanup from active streams map
        active_inner.handles.lock().await.remove(&sid);
    })
}

/// Cancel an active stream by stream_id.
#[tauri::command]
pub(crate) async fn allframe_stream_cancel<R: Runtime>(
    stream_id: String,
    app: tauri::AppHandle<R>,
    active: tauri::State<'_, Arc<ActiveStreams>>,
) -> Result<(), TauriServerError> {
    let mut handles = active.handles.lock().await;
    match handles.remove(&stream_id) {
        Some(abort_handle) => {
            abort_handle.abort();
            // The stream's StreamReceiver will be dropped when the task is aborted,
            // which auto-cancels the CancellationToken.
            let _ = app.emit(
                &format!("{}:cancelled", stream_event("unknown", &stream_id)),
                &(),
            );
            Ok(())
        }
        None => Err(TauriServerError::ExecutionFailed(format!(
            "Stream not found or already completed: {stream_id}"
        ))),
    }
}

/// Create a Tauri 2.x plugin that exposes AllFrame handlers via IPC.
///
/// The Tauri `AppHandle<R>` is automatically injected as state during plugin
/// setup, so handlers registered with `register_with_state::<AppHandle<R>, …>`
/// (or any `*_with_state*` variant) can access it directly.
///
/// # Example
///
/// ```rust,ignore
/// use allframe_core::router::{Router, State};
/// use std::sync::Arc;
/// use tauri::AppHandle;
///
/// fn main() {
///     let mut router = Router::new();
///     router.register("greet", || async { "Hello!".to_string() });
///
///     // AppHandle<tauri::Wry> is auto-injected — handlers can request it:
///     router.register_with_state_only::<AppHandle<tauri::Wry>, _, _>(
///         "send_notification",
///         |app: State<Arc<AppHandle<tauri::Wry>>>| async move {
///             // app.emit("event", &payload).unwrap();
///             "sent".to_string()
///         },
///     );
///
///     tauri::Builder::default()
///         .plugin(allframe_tauri::init(router))
///         .run(tauri::generate_context!())
///         .unwrap();
/// }
/// ```
pub fn init<R: Runtime>(router: Router) -> TauriPlugin<R> {
    build_plugin(move |app| {
        let mut router = router;
        router.inject_state(app.app_handle().clone());
        app.manage(TauriServer::new(router));
        app.manage(Arc::new(ActiveStreams::new()));
        Ok(())
    })
}

/// Internal helper: creates the plugin with invoke_handler and a custom setup closure.
/// Used by both `init()` and `BootBuilder::build()`.
pub(crate) fn build_plugin<R, F>(setup: F) -> TauriPlugin<R>
where
    R: Runtime,
    F: FnOnce(&tauri::AppHandle<R>) -> Result<(), Box<dyn std::error::Error>> + Send + 'static,
{
    PluginBuilder::new(PLUGIN_NAME)
        .invoke_handler(tauri::generate_handler![
            allframe_list,
            allframe_call,
            allframe_stream,
            allframe_stream_cancel,
        ])
        .setup(move |app, _api| {
            setup(app.app_handle())?;
            Ok(())
        })
        .build()
}

/// Create a Tauri 2.x plugin with shared state for dependency injection.
///
/// Convenience wrapper that calls `router.with_state(state)` before
/// constructing the plugin. The Tauri `AppHandle<R>` is also automatically
/// injected (see [`init`]).
///
/// # Example
///
/// ```rust,ignore
/// use allframe_core::router::Router;
///
/// struct AppState { db: DbPool }
///
/// fn main() {
///     let state = AppState { db: pool };
///     let mut router = Router::new().with_state(state);
///     router.register_with_state_only::<AppState, _, _>("health", |s| async move {
///         format!("ok")
///     });
///
///     tauri::Builder::default()
///         .plugin(allframe_tauri::init_with_state(router))
///         .run(tauri::generate_context!())
///         .unwrap();
/// }
/// ```
pub fn init_with_state<R: Runtime, S: Send + Sync + 'static>(
    router: Router,
    state: S,
) -> TauriPlugin<R> {
    let router = router.with_state(state);
    init(router)
}

/// Create a [`BootBuilder`](crate::boot::BootBuilder) for configuring
/// an async boot phase before the app renders.
///
/// # Example
///
/// ```rust,ignore
/// tauri::Builder::default()
///     .plugin(
///         allframe_tauri::builder(router)
///             .on_boot(2, |ctx| async move {
///                 let store = open_store(&ctx.data_dir()?).await
///                     .map_err(|e| BootError::Failed(e.to_string()))?;
///                 ctx.inject_state(store);
///                 ctx.emit_progress("Store ready");
///                 Ok(())
///             })
///             .build(),
///     )
///     .run(tauri::generate_context!())
///     .unwrap();
/// ```
pub fn builder<R: Runtime>(router: Router) -> crate::boot::BootBuilder<R> {
    crate::boot::BootBuilder::new(router)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── Plugin name identity ──────────────────────────────────────────

    #[test]
    fn plugin_name_matches_crate_name() {
        // The Tauri 2 ACL system resolves permissions by the crate name
        // (allframe-tauri). The runtime plugin name must match exactly.
        assert_eq!(PLUGIN_NAME, "allframe-tauri");
    }

    #[test]
    fn plugin_name_contains_hyphen() {
        // Regression: the old value "allframe" (no hyphen) caused ACL
        // mismatch because build.rs generates permissions under "allframe-tauri".
        assert!(
            PLUGIN_NAME.contains('-'),
            "Plugin name must include hyphen to match crate-derived ACL identifier"
        );
    }

    // ─── Event name formatting ─────────────────────────────────────────

    #[test]
    fn stream_event_uses_plugin_name_prefix() {
        let event = stream_event("my_handler", "abc-123");
        assert_eq!(event, "allframe-tauri:stream:my_handler:abc-123");
    }

    #[test]
    fn stream_event_complete_suffix() {
        let base = stream_event("handler", "id1");
        let complete = format!("{base}:complete");
        assert_eq!(complete, "allframe-tauri:stream:handler:id1:complete");
    }

    #[test]
    fn stream_event_error_suffix() {
        let base = stream_event("handler", "id1");
        let error = format!("{base}:error");
        assert_eq!(error, "allframe-tauri:stream:handler:id1:error");
    }

    #[test]
    fn boot_progress_event_uses_plugin_name() {
        assert_eq!(boot_progress_event(), "allframe-tauri:boot-progress");
    }

    #[test]
    fn stream_event_does_not_use_old_prefix() {
        // Regression: events previously used "allframe:" prefix
        let event = stream_event("handler", "id");
        assert!(
            !event.starts_with("allframe:"),
            "Event must not use the old 'allframe:' prefix (should be 'allframe-tauri:')"
        );
    }

    // ─── Stream id resolution ──────────────────────────────────────────

    #[test]
    fn stream_id_is_minted_when_the_client_sends_none() {
        let active: HashMap<String, ()> = HashMap::new();
        let id = resolve_stream_id(None, &active).expect("a fresh id");
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "minted id {id} is a uuid");
    }

    #[test]
    fn stream_id_from_the_client_is_used_as_given() {
        let active: HashMap<String, ()> = HashMap::new();
        let id = resolve_stream_id(Some("9b2f-client_id".to_string()), &active).expect("accepted");
        assert_eq!(id, "9b2f-client_id");
    }

    #[test]
    fn stream_id_already_active_is_refused() {
        let mut active: HashMap<String, ()> = HashMap::new();
        active.insert("taken".to_string(), ());
        let err = resolve_stream_id(Some("taken".to_string()), &active).expect_err("duplicate");
        assert!(err.to_string().contains("already in use"), "{err}");
    }

    #[test]
    fn stream_id_that_would_change_the_event_name_is_refused() {
        let active: HashMap<String, ()> = HashMap::new();
        for bad in ["", "a:complete", "has space", "slash/id", &"x".repeat(129)] {
            assert!(
                resolve_stream_id(Some(bad.to_string()), &active).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_that_finishes_before_registration_leaves_no_handle() {
        let active = Arc::new(ActiveStreams::new());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let task_active = active.clone();

        let id = active
            .start(Some("fast".to_string()), move |sid| {
                let task = tokio::spawn(async move {
                    task_active.handles.lock().await.remove(&sid);
                    let _ = done_tx.send(());
                });
                // Let the task reach its cleanup before `start` registers it.
                std::thread::sleep(std::time::Duration::from_millis(50));
                Ok(task)
            })
            .await
            .expect("started");
        done_rx.await.expect("task ran");

        assert_eq!(id, "fast");
        assert!(
            active.handles.lock().await.is_empty(),
            "a finished stream's abort handle is never removed"
        );
    }

    #[tokio::test]
    async fn stream_whose_handler_fails_to_start_registers_nothing() {
        let active = ActiveStreams::new();
        let err = active
            .start(Some("nope".to_string()), |_| {
                Err(TauriServerError::HandlerNotFound("missing".to_string()))
            })
            .await
            .expect_err("start fails");

        assert!(err.to_string().contains("missing"), "{err}");
        assert!(active.handles.lock().await.is_empty());
    }

    #[test]
    fn boot_progress_event_does_not_use_old_prefix() {
        let event = boot_progress_event();
        assert!(
            !event.starts_with("allframe:"),
            "Boot progress event must not use the old 'allframe:' prefix"
        );
    }
}
