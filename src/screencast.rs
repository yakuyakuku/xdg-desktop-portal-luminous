use std::collections::{HashMap, HashSet};

use libwayshot::WayshotConnection;
use stream_message::SERVER_SOCK;
use zbus::interface;

use zbus::{
    ObjectPath, OwnedVariant, Type, Variant,
    as_variant::{self, optional},
};

use serde::{Deserialize, Serialize};

use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{Receiver, Sender},
};

use crate::pipewirethread::{CastTarget, cache_rgba_frame, get_cached_rgba_frame};
use crate::utils::get_selection_from_socket;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;

use crate::PortalResponse;
use crate::pipewirethread::ScreencastThread;
use crate::remotedesktop::{LuminousData, RestoreData};
use crate::request::{RequestCloseAction, RequestInterface};
use crate::session::{
    CursorMode, PersistMode, SESSIONS, Session, SessionType, SourceType, append_session,
};
use tokio::sync::oneshot;

use crate::dialog::{CopySelect, Message, TopLevelInfo, WlOutputInfo};

//use libwaysip::{SelectionType, WaySip};

#[derive(Type, Debug, Default, Serialize, Deserialize)]
/// Specified options for a [`Screencast::create_session`] request.
#[zvariant(signature = "dict")]
struct SessionCreateResult {
    #[serde(with = "as_variant")]
    session_id: String,
}

#[derive(Type, Debug, Default, Serialize, Deserialize)]
/// Specified options for a [`Screencast::select_sources`] request.
#[zvariant(signature = "dict")]
pub struct SelectSourcesOptions {
    /// A string that will be used as the last element of the handle.
    /// What types of content to record.    
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub types: Option<SourceType>,
    /// Whether to allow selecting multiple sources.
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub multiple: Option<bool>,
    /// Determines how the cursor will be drawn in the screen cast stream.
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub cursor_mode: Option<CursorMode>,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub restore_data: Option<RestoreData>,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    pub persist_mode: Option<PersistMode>,
}

#[derive(Clone, Serialize, Deserialize, Type, Default, Debug)]
/// A PipeWire stream.
pub struct Stream(u32, StreamProperties);

#[derive(Clone, Default, Type, Debug, Serialize, Deserialize)]
/// The stream properties.
#[zvariant(signature = "dict")]
struct StreamProperties {
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    id: Option<String>,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    position: Option<(i32, i32)>,
    #[serde(with = "as_variant")]
    size: (i32, i32),
    #[serde(with = "as_variant")]
    source_type: SourceType,
}

#[derive(Clone, Default, Debug, Type, Serialize, Deserialize)]
#[zvariant(signature = "dict")]
struct StartReturnValue {
    #[serde(with = "as_variant")]
    streams: Vec<Stream>,
    #[serde(with = "as_variant")]
    persist_mode: u32,
    #[serde(with = "optional", skip_serializing_if = "Option::is_none", default)]
    restore_data: Option<RestoreData>,
}

#[derive(Clone, Debug)]
enum SelectedTarget {
    Screen {
        name: String,
        show_cursor: bool,
    },
    Window {
        identifier: String,
        app_id: String,
        title: String,
        show_cursor: bool,
    },
}

static RESTORE_TOKENS: LazyLock<Arc<Mutex<HashMap<String, SelectedTarget>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(HashMap::new())));
static RESTORE_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);
static PICKER_GENERATION: AtomicU64 = AtomicU64::new(1);
static IN_FLIGHT_THUMBS: LazyLock<std::sync::Mutex<HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

struct InFlightThumbGuard(String);

impl Drop for InFlightThumbGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = IN_FLIGHT_THUMBS.lock() {
            set.remove(&self.0);
        }
    }
}

/// Box-downscale an RGBA buffer to fit within `max_w x max_h` (preserving aspect ratio)
/// so the iced picker only uploads tiny ~0.5MB preview textures instead of 8–33MB full frames.
fn make_thumbnail_handle(w: u32, h: u32, rgba: &[u8]) -> iced::widget::image::Handle {
    const MAX_W: u32 = 480;
    const MAX_H: u32 = 270;

    if w == 0
        || h == 0
        || rgba.len() < (w as usize).saturating_mul(h as usize).saturating_mul(4)
    {
        return iced::widget::image::Handle::from_rgba(w, h, rgba.to_vec());
    }

    if w <= MAX_W && h <= MAX_H {
        return iced::widget::image::Handle::from_rgba(w, h, rgba.to_vec());
    }

    let scale = (MAX_W as f32 / w as f32).min(MAX_H as f32 / h as f32);
    let dst_w = ((w as f32 * scale).round() as u32).max(1);
    let dst_h = ((h as f32 * scale).round() as u32).max(1);

    let src_w = w as usize;
    let src_h = h as usize;
    let out_w = dst_w as usize;
    let out_h = dst_h as usize;
    let mut out = vec![0u8; out_w * out_h * 4];

    for dy in 0..out_h {
        let y0 = dy * src_h / out_h;
        let y1 = ((dy + 1) * src_h / out_h).max(y0 + 1).min(src_h);
        for dx in 0..out_w {
            let x0 = dx * src_w / out_w;
            let x1 = ((dx + 1) * src_w / out_w).max(x0 + 1).min(src_w);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            let mut a = 0u32;
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            for sy in y0..y1 {
                let row = sy * src_w * 4;
                for sx in x0..x1 {
                    let off = row + sx * 4;
                    r += rgba[off] as u32;
                    g += rgba[off + 1] as u32;
                    b += rgba[off + 2] as u32;
                    a += rgba[off + 3] as u32;
                }
            }
            let dst_off = (dy * out_w + dx) * 4;
            out[dst_off] = (r / count) as u8;
            out[dst_off + 1] = (g / count) as u8;
            out[dst_off + 2] = (b / count) as u8;
            out[dst_off + 3] = (a / count) as u8;
        }
    }

    iced::widget::image::Handle::from_rgba(dst_w, dst_h, out)
}

pub struct CastSessionData {
    session_handle: String,
    cast_thread: ScreencastThread,
}
pub static CAST_SESSIONS: LazyLock<Arc<Mutex<Vec<CastSessionData>>>> =
    LazyLock::new(|| Arc::new(Mutex::new(Vec::new())));

pub async fn append_cast_session(session: CastSessionData) {
    let mut sessions = CAST_SESSIONS.lock().await;
    sessions.push(session)
}

pub async fn remove_cast_session(path: &str) {
    let removed = {
        let mut sessions = CAST_SESSIONS.lock().await;
        let Some(index) = sessions
            .iter()
            .position(|the_session| the_session.session_handle == path)
        else {
            return;
        };
        sessions.remove(index)
    };
    let handle = removed.session_handle.clone();
    let _ = tokio::task::spawn_blocking(move || {
        removed.cast_thread.stop();
    })
    .await;
    tracing::info!("session {} is stopped", handle);
}

pub struct ScreenCastBackend {
    pub toplevel_capture_support: bool,
    pub sender: Sender<Message>,
    pub receiver: Receiver<CopySelect>,
}

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCastBackend {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        4
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        (CursorMode::Hidden | CursorMode::Embedded | CursorMode::Metadata).bits()
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        if self.toplevel_capture_support {
            (SourceType::Monitor | SourceType::Window).bits()
        } else {
            SourceType::Monitor.bits()
        }
    }

    async fn create_session(
        &self,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: String,
        _options: HashMap<String, Variant<'_>>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<PortalResponse<SessionCreateResult>> {
        tracing::info!(
            "Start casting: path :{}, appid: {}",
            request_handle.as_str(),
            app_id
        );
        server
            .at(
                request_handle.clone(),
                RequestInterface {
                    handle_path: request_handle.clone().into(),
                    close_action: None,
                },
            )
            .await?;
        let current_session = Session::new(session_handle.clone(), SessionType::ScreenCast);
        append_session(current_session.clone()).await;
        server.at(session_handle.clone(), current_session).await?;
        Ok(PortalResponse::Success(SessionCreateResult {
            session_id: session_handle.to_string(),
        }))
    }

    async fn select_sources(
        &self,
        _request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: String,
        options: SelectSourcesOptions,
    ) -> zbus::fdo::Result<PortalResponse<HashMap<String, OwnedVariant>>> {
        let mut locked_sessions = SESSIONS.lock().await;
        let Some(index) = locked_sessions
            .iter()
            .position(|this_session| this_session.handle_path == session_handle.clone().into())
        else {
            tracing::warn!("No session is created or it is removed");
            return Ok(PortalResponse::Other);
        };
        tracing::info!(
            "SelectSources session={} types={:?} persist_mode={:?} restore_data={:?}",
            session_handle.as_str(),
            options.types,
            options.persist_mode,
            options.restore_data
        );
        locked_sessions[index].set_screencast_options(options);
        Ok(PortalResponse::Success(HashMap::new()))
    }

    async fn start(
        &mut self,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, Variant<'_>>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<PortalResponse<StartReturnValue>> {
        let cast_sessions = CAST_SESSIONS.lock().await;
        if let Some(session) = cast_sessions
            .iter()
            .find(|session| session.session_handle == session_handle.to_string())
        {
            return Ok(PortalResponse::Success(StartReturnValue {
                streams: vec![Stream(
                    session.cast_thread.node_id(),
                    StreamProperties::default(),
                )],
                ..Default::default()
            }));
        }
        drop(cast_sessions);

        let locked_sessions = SESSIONS.lock().await;
        let Some(index) = locked_sessions
            .iter()
            .position(|this_session| this_session.handle_path == session_handle.clone().into())
        else {
            tracing::warn!("No session is created or it is removed");
            return Ok(PortalResponse::Other);
        };

        let current_session = locked_sessions[index].clone();
        if current_session.session_type != SessionType::ScreenCast {
            return Ok(PortalResponse::Other);
        }
        drop(locked_sessions);

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let _ = server
            .at(
                request_handle.clone(),
                RequestInterface {
                    handle_path: request_handle.clone().into(),
                    close_action: Some(RequestCloseAction {
                        cancel_sender: Arc::new(std::sync::Mutex::new(Some(cancel_tx))),
                        ui_sender: self.sender.clone(),
                        close_message: Some(Message::CloseScreenCastPrompt),
                    }),
                },
            )
            .await;

        let mut show_cursor = current_session.cursor_mode.show_cursor();

        // Check if xdg-desktop-portal supplied valid restore_data so we skip the second picker dialog.
        let restored_token_key = current_session
            .restore_data
            .as_ref()
            .filter(|rd| rd.vendor_name == crate::remotedesktop::VENDOR_NAME)
            .map(|rd| rd.data.display.clone());
        let restored_selection = if let Some(ref key) = restored_token_key {
            let tokens = RESTORE_TOKENS.lock().await;
            let found = tokens.get(key).cloned();
            if found.is_some() {
                tracing::info!("Restoring screencast source from restore_data key={key}");
            }
            found
        } else {
            None
        };

        let selection = if let Some(restored) = restored_selection {
            Some(restored)
        } else {
            let connection = WayshotConnection::new().map_err(|e| {
                zbus::Error::Failure(format!("cannot connect to wayland compositor: {e}"))
            })?;

            let top_levels = connection.get_all_toplevels();
            let outputs = connection.get_all_outputs();

            let sel = if SERVER_SOCK.exists() {
                let monitors: Vec<String> =
                    outputs.iter().map(|output| output.name.clone()).collect();
                let index = get_selection_from_socket(monitors)?;
                outputs.get(index as usize).map(|o| SelectedTarget::Screen {
                    name: o.name.clone(),
                    show_cursor,
                })
            } else {
                // Drain any stale responses left over from previously closed/cancelled dialogs
                while self.receiver.try_recv().is_ok() {}

                let generation = PICKER_GENERATION.fetch_add(1, Ordering::Relaxed);

                // Pre-fill thumbnails instantly from LAST_FRAME_CACHE so the picker opens
                // in <20ms with zero blocking, then stream fresh thumbnails in asynchronously.
                let top_levels_iced: Vec<TopLevelInfo> = if self.toplevel_capture_support {
                    top_levels
                        .iter()
                        .map(|top_level| {
                            let cache_key = if !top_level.identifier.is_empty() {
                                format!("window:{}", top_level.identifier)
                            } else {
                                format!("window:{}:{}", top_level.app_id, top_level.title)
                            };
                            let image = get_cached_rgba_frame(&cache_key)
                                .map(|(w, h, raw)| make_thumbnail_handle(w, h, &raw));
                            TopLevelInfo {
                                top_level: top_level.clone(),
                                image,
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let outputs_iced: Vec<WlOutputInfo> = outputs
                    .iter()
                    .map(|output| {
                        let cache_key = format!("screen:{}", output.name);
                        let image = get_cached_rgba_frame(&cache_key)
                            .map(|(w, h, raw)| make_thumbnail_handle(w, h, &raw));
                        WlOutputInfo {
                            output: output.clone(),
                            image,
                        }
                    })
                    .collect();

                let _ = self
                    .sender
                    .send(Message::ScreenCastOpen {
                        generation,
                        top_levels: top_levels_iced,
                        screens: outputs_iced,
                        show_cursor,
                    })
                    .await;

                // Spawn async progressive thumbnail refreshes for outputs
                for (index, output) in outputs.iter().enumerate() {
                    let out_name = output.name.clone();
                    let cache_key = format!("screen:{out_name}");
                    let should_spawn = IN_FLIGHT_THUMBS
                        .lock()
                        .map(|mut set| set.insert(cache_key.clone()))
                        .unwrap_or(false);
                    if !should_spawn {
                        continue;
                    }
                    let mut ui_tx = self.sender.clone();
                    std::thread::spawn(move || {
                        let _guard = InFlightThumbGuard(cache_key.clone());
                        let Ok(way_conn) = WayshotConnection::new() else {
                            return;
                        };
                        let Some(matched) = way_conn
                            .get_all_outputs()
                            .into_iter()
                            .find(|o| o.name == out_name)
                        else {
                            return;
                        };
                        if let Ok(data) = way_conn.screenshot_single_output(matched, show_cursor) {
                            let rgba_data = data.to_rgba8();
                            let w = rgba_data.width();
                            let h = rgba_data.height();
                            let raw = rgba_data.into_raw();
                            let thumb = make_thumbnail_handle(w, h, &raw);
                            cache_rgba_frame(&cache_key, w, h, raw);
                            let _ = ui_tx.try_send(Message::ScreenCastThumbnail {
                                generation,
                                is_screen: true,
                                index,
                                image: thumb,
                            });
                        }
                    });
                }

                // Spawn async progressive thumbnail refreshes for windows
                if self.toplevel_capture_support {
                    for (index, top_level) in top_levels.iter().enumerate() {
                        let target_id = top_level.identifier.clone();
                        let target_app = top_level.app_id.clone();
                        let target_title = top_level.title.clone();
                        let cache_key = if !target_id.is_empty() {
                            format!("window:{target_id}")
                        } else {
                            format!("window:{target_app}:{target_title}")
                        };
                        let should_spawn = IN_FLIGHT_THUMBS
                            .lock()
                            .map(|mut set| set.insert(cache_key.clone()))
                            .unwrap_or(false);
                        if !should_spawn {
                            continue;
                        }
                        let mut ui_tx = self.sender.clone();
                        std::thread::spawn(move || {
                            let _guard = InFlightThumbGuard(cache_key.clone());
                            let Ok(way_conn) = WayshotConnection::new() else {
                                return;
                            };
                            let Some(tl) = way_conn.get_all_toplevels().into_iter().find(|t| {
                                (!target_id.is_empty() && t.identifier == target_id)
                                    || (t.app_id == target_app && t.title == target_title)
                            }) else {
                                return;
                            };
                            if let Ok(data) = way_conn.screenshot_toplevel(tl, show_cursor) {
                                let rgba_data = data.to_rgba8();
                                let w = rgba_data.width();
                                let h = rgba_data.height();
                                let raw = rgba_data.into_raw();
                                let thumb = make_thumbnail_handle(w, h, &raw);
                                cache_rgba_frame(&cache_key, w, h, raw);
                                let _ = ui_tx.try_send(Message::ScreenCastThumbnail {
                                    generation,
                                    is_screen: false,
                                    index,
                                    image: thumb,
                                });
                            }
                        });
                    }
                }

                let select = tokio::select! {
                    res = self.receiver.next() => res,
                    _ = cancel_rx => {
                        tracing::info!("Screencast start request cancelled by client");
                        None
                    }
                };

                match select {
                    Some(CopySelect::Screen {
                        index,
                        show_cursor: chosen_cursor,
                    }) => outputs.get(index).map(|o| SelectedTarget::Screen {
                        name: o.name.clone(),
                        show_cursor: chosen_cursor,
                    }),
                    Some(CopySelect::Window {
                        index,
                        show_cursor: chosen_cursor,
                    }) => top_levels.get(index).map(|t| SelectedTarget::Window {
                        identifier: t.identifier.clone(),
                        app_id: t.app_id.clone(),
                        title: t.title.clone(),
                        show_cursor: chosen_cursor,
                    }),
                    _ => None,
                }
            };

            drop(connection);
            sel
        };

        let _ = server
            .remove::<RequestInterface, &ObjectPath<'_>>(&request_handle)
            .await;

        let Some(selected) = selection else {
            return Ok(PortalResponse::Cancelled);
        };

        // Open a dedicated, unshared Wayland connection exclusively for the PipeWire cast thread
        let cast_connection = libwayshot::WayshotConnection::new().map_err(|e| {
            zbus::Error::Failure(format!("cannot open dedicated wayland connection: {e}"))
        })?;

        let (target, source_type, source_key) = match &selected {
            SelectedTarget::Screen {
                name,
                show_cursor: chosen_cursor,
            } => {
                show_cursor = *chosen_cursor;
                let out = cast_connection
                    .get_all_outputs()
                    .into_iter()
                    .find(|o| &o.name == name)
                    .ok_or_else(|| zbus::Error::Failure(format!("output {name} no longer exists")))?;
                (
                    CastTarget::Screen(out.wl_output.clone()),
                    SourceType::Monitor,
                    format!("screen:{name}"),
                )
            }
            SelectedTarget::Window {
                identifier,
                app_id,
                title,
                show_cursor: chosen_cursor,
            } => {
                show_cursor = *chosen_cursor;
                let tl = cast_connection
                    .get_all_toplevels()
                    .into_iter()
                    .find(|t| {
                        (!identifier.is_empty() && &t.identifier == identifier)
                            || (&t.app_id == app_id && &t.title == title)
                    })
                    .ok_or_else(|| {
                        zbus::Error::Failure(format!("window '{title}' no longer exists"))
                    })?;
                let cache_key = if !identifier.is_empty() {
                    format!("window:{identifier}")
                } else {
                    format!("window:{app_id}:{title}")
                };
                (
                    CastTarget::TopLevel(tl.handle.clone()),
                    SourceType::Window,
                    cache_key,
                )
            }
        };

        let cast_thread =
            ScreencastThread::start_cast_with_key(show_cursor, target, source_key, cast_connection)
            .await
            .map_err(|e| {
                zbus::Error::Failure(format!("cannot start pipewire stream, error: {e}"))
            })?;

        let node_id = cast_thread.node_id();

        append_cast_session(CastSessionData {
            session_handle: session_handle.to_string(),
            cast_thread,
        })
        .await;

        let (persist_mode, restore_data) = if current_session.persist_mode != PersistMode::DoNot {
            let key = restored_token_key.unwrap_or_else(|| {
                let id = RESTORE_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
                format!("luminous-restore-{id}")
            });
            let mut tokens = RESTORE_TOKENS.lock().await;
            tokens.insert(key.clone(), selected);
            (
                current_session.persist_mode as u32,
                Some(RestoreData::new(LuminousData { display: key })),
            )
        } else {
            (0, None)
        };

        Ok(PortalResponse::Success(StartReturnValue {
            streams: vec![Stream(
                node_id,
                StreamProperties {
                    source_type,
                    ..Default::default()
                },
            )],
            persist_mode,
            restore_data,
        }))
    }
}
