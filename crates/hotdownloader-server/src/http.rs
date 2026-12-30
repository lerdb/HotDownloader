//! 独立进程的任务 HTTP 与 SSE 入口。连接只借用进程级运行时，不拥有下载任务。

use std::convert::Infallible;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use hotdownloader_core::platforms::qqmusic::login::{self as qq_login, LoginCredentialStore};
use hotdownloader_core::playback::{self, PlaybackRequest};
use hotdownloader_core::settings::patch::{SettingsPatch, SettingsPatchError};
use hotdownloader_core::task::contract::CreateTaskRequest;
use hotdownloader_core::task::service::TaskService;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::music::{self, MusicRequest};
use crate::runtime::ServerRuntime;

type HttpBody = http_body_util::combinators::UnsyncBoxBody<Bytes, Infallible>;

#[cfg(test)]
#[path = "playback_http_tests.rs"]
mod playback_tests;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteRequest {
    #[serde(default)]
    delete_file: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryRequest {
    quality: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManualLoginRequest {
    uin: String,
    authst: String,
    refresh_token: Option<String>,
    refresh_key: Option<String>,
    access_token: Option<String>,
    openid: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchRemoveRequest {
    task_ids: Vec<String>,
    #[serde(default)]
    delete_file: bool,
}

fn json_response(status: StatusCode, value: Value) -> Response<HttpBody> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(bytes)).boxed_unsync())
        .expect("固定的 HTTP 响应头应始终有效")
}

fn error_response(status: StatusCode, message: impl AsRef<str>) -> Response<HttpBody> {
    json_response(status, json!({ "error": message.as_ref() }))
}

fn static_response(web_dir: &Path, url_path: &str) -> Response<HttpBody> {
    let relative = if url_path == "/" {
        "index.html"
    } else {
        url_path.trim_start_matches('/')
    };
    let path = Path::new(relative);
    // 仅允许 Vite 产物中的普通相对路径，阻止请求读取数据目录和进程文件。
    if relative.contains('%')
        || relative.contains('\\')
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return error_response(StatusCode::NOT_FOUND, "静态资源不存在");
    }
    let file = web_dir.join(path);
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "静态资源不存在"),
    };
    let content_type = match file.extension().and_then(|ext| ext.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "same-origin")
        .body(Full::new(Bytes::from(bytes)).boxed_unsync())
        .expect("固定的静态资源响应头应始终有效")
}

async fn playback_stream(
    request: &Request<Incoming>,
    runtime: &ServerRuntime,
    id: &str,
) -> Response<HttpBody> {
    let Some(source) = runtime.playback.get(id) else {
        return error_response(StatusCode::NOT_FOUND, "试听链接已失效，请重新试听");
    };
    let range = request
        .headers()
        .get("range")
        .and_then(|value| value.to_str().ok());
    let upstream =
        match playback::open_stream(&source, range, request.method() == Method::HEAD).await {
            Ok(response) => response,
            Err(error) => return error_response(StatusCode::BAD_GATEWAY, error),
        };
    if !matches!(upstream.status().as_u16(), 200 | 206 | 416) {
        return error_response(StatusCode::BAD_GATEWAY, "音源暂时无法播放，请重新试听");
    }
    let mut response = Response::builder()
        .status(upstream.status().as_u16())
        .header("content-type", &source.content_type)
        .header("cache-control", "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff");
    for name in [
        "content-length",
        "content-range",
        "accept-ranges",
        "content-encoding",
    ] {
        if let Some(value) = upstream.headers().get(name) {
            response = response.header(name, value);
        }
    }
    if request.method() == Method::HEAD {
        return response
            .body(Full::new(Bytes::new()).boxed_unsync())
            .unwrap();
    }
    let (sender, receiver) = mpsc::channel::<Bytes>(4);
    tokio::spawn(async move {
        let mut bytes = upstream.bytes_stream();
        loop {
            tokio::select! {
                _ = sender.closed() => break,
                chunk = bytes.next() => match chunk {
                    Some(Ok(chunk)) => if sender.send(chunk).await.is_err() { break; },
                    Some(Err(error)) => { log::warn!("试听音频流中断: {error}"); break; },
                    None => break,
                }
            }
        }
    });
    let frames = stream::unfold(receiver, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|bytes| (Ok::<_, Infallible>(Frame::data(bytes)), receiver))
    });
    response
        .body(StreamBody::new(frames).boxed_unsync())
        .unwrap()
}

async fn read_json(request: Request<Incoming>) -> Result<Value, String> {
    // 限制 API 请求体大小，避免误上传大文件占满服务进程内存。
    let body = Limited::new(request.into_body(), 1024 * 1024);
    let bytes = body
        .collect()
        .await
        .map_err(|error| format!("读取请求体失败: {error}"))?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(|error| format!("解析 JSON 失败: {error}"))
}

async fn read_optional_json(request: Request<Incoming>) -> Result<Value, String> {
    let body = Limited::new(request.into_body(), 1024 * 1024);
    let bytes = body
        .collect()
        .await
        .map_err(|error| format!("读取请求体失败: {error}"))?
        .to_bytes();
    if bytes.is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_slice(&bytes).map_err(|error| format!("解析 JSON 失败: {error}"))
    }
}

fn sse_frame(event: &str, data: &str) -> Bytes {
    // serde_json 的字符串不会包含原始换行；任务事件同样以 JSON 编码后发送。
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

fn event_stream(runtime: Arc<ServerRuntime>) -> Response<HttpBody> {
    let mut events = runtime.events.subscribe();
    let mut queue = runtime.engine.queue.subscribe();
    queue.mark_changed();
    let (sender, receiver) = mpsc::channel::<Bytes>(64);

    // 先订阅，再发快照。两者之间发生的更新会作为增量事件补发。
    // 如果消费者落后导致广播队列溢出，则再发一份快照恢复一致性。
    tokio::spawn(async move {
        let snapshot = json!(runtime.tasks.list()).to_string();
        if sender
            .send(sse_frame("task-snapshot", &snapshot))
            .await
            .is_err()
        {
            return;
        }
        let settings = json!(runtime.environment.settings_snapshot()).to_string();
        if sender
            .send(sse_frame("settings-snapshot", &settings))
            .await
            .is_err()
        {
            return;
        }
        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
        loop {
            tokio::select! {
                result = queue.changed() => {
                    if result.is_err() { break; }
                    let status = json!(&*queue.borrow_and_update()).to_string();
                    if sender.send(sse_frame("queue-updated", &status)).await.is_err() {
                        break;
                    }
                }
                event = events.recv() => {
                    let frame = match event {
                        Ok(event) => sse_frame(event.name, &event.data),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // 设置和任务共用广播队列，丢失增量时两种快照都要补齐。
                            let tasks = json!(runtime.tasks.list()).to_string();
                            let settings = json!(runtime.environment.settings_snapshot()).to_string();
                            if sender.send(sse_frame("settings-snapshot", &settings)).await.is_err() {
                                break;
                            }
                            sse_frame("task-snapshot", &tasks)
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    if sender.send(frame).await.is_err() {
                        break;
                    }
                }
                _ = heartbeat.tick() => {
                    if sender.send(Bytes::from_static(b": heartbeat\n\n")).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let frames = stream::unfold(receiver, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|bytes| (Ok::<_, Infallible>(Frame::data(bytes)), receiver))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(StreamBody::new(frames).boxed_unsync())
        .expect("固定的 SSE 响应头应始终有效")
}

/// 所有任务变更都进入共享 TaskService；HTTP 层只做协议解析和响应编码。
pub async fn handle(
    request: Request<Incoming>,
    runtime: Arc<ServerRuntime>,
) -> Result<Response<HttpBody>, Infallible> {
    let path = request.uri().path().to_string();
    if path == "/healthz" {
        // 请求能到达并得到响应，就表示 HTTP 服务仍在运行；下载任务状态不参与判断。
        return Ok(if request.method() == Method::GET {
            json_response(StatusCode::OK, json!({ "status": "ok" }))
        } else {
            error_response(StatusCode::METHOD_NOT_ALLOWED, "健康检查只支持 GET")
        });
    }
    if !path.starts_with("/api/") && path != "/api" {
        return Ok(if request.method() == Method::GET {
            static_response(&runtime.web_dir, &path)
        } else {
            error_response(StatusCode::METHOD_NOT_ALLOWED, "静态资源只支持 GET")
        });
    }
    if path == "/api/auth/mode" {
        return Ok(if request.method() == Method::GET {
            json_response(StatusCode::OK, json!({ "mode": runtime.auth.mode() }))
        } else {
            error_response(StatusCode::METHOD_NOT_ALLOWED, "认证模式只支持 GET")
        });
    }
    // 音频元素不能附加 Authorization；只接受已认证请求创建的随机短期会话。
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        if let Some(id) = path.strip_prefix("/api/playback/") {
            return Ok(playback_stream(&request, &runtime, id).await);
        }
    }
    let authorization = request
        .headers()
        .get("authorization")
        .and_then(|header| header.to_str().ok());
    if !runtime.auth.accepts(authorization) {
        return Ok(error_response(StatusCode::UNAUTHORIZED, "访问凭据无效"));
    }
    let method = request.method().clone();
    let page_query =
        crate::monitor::queries::PageQuery::from_query(request.uri().query().unwrap_or(""));
    let service = TaskService::new(
        &runtime.tasks,
        &runtime.engine,
        runtime.environment.as_ref(),
    );

    let response = match (method, path.as_str()) {
        (Method::POST, "/api/playback") => match read_json(request).await {
            Ok(value) => match serde_json::from_value::<PlaybackRequest>(value) {
                Ok(input) => {
                    match playback::resolve(runtime.playback_links.as_ref(), input).await {
                        Ok(source) => match runtime.playback.insert(source) {
                            Ok(source) => json_response(StatusCode::OK, json!(source)),
                            Err(error) => error_response(StatusCode::TOO_MANY_REQUESTS, error),
                        },
                        Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                    }
                }
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            },
            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
        },
        (Method::DELETE, path) if path.starts_with("/api/playback/") => {
            runtime
                .playback
                .remove(path.trim_start_matches("/api/playback/"));
            json_response(StatusCode::OK, json!({ "ok": true }))
        }
        (Method::GET, "/api/library") => {
            monitor_result(runtime.monitors.library_status(&runtime.environment))
        }
        (Method::POST, "/api/library/scan") => {
            monitor_result(runtime.monitors.scan(&runtime).await.map(|r| json!(r)))
        }
        (Method::GET, "/api/library/issues") => {
            monitor_result(page_query.and_then(|q| runtime.monitors.store.issue_page(&q)))
        }
        (Method::GET, "/api/monitors") => monitor_result(runtime.monitors.list()),
        (Method::POST, "/api/monitors") => {
            match read_json(request).await.and_then(|v| {
                serde_json::from_value::<crate::monitor::MonitorInput>(v).map_err(|e| e.to_string())
            }) {
                Ok(input) => {
                    monitor_result(runtime.monitors.save(None, input).await.map(|m| json!(m)))
                }
                Err(error) => monitor_result(Err(error)),
            }
        }
        (Method::GET, path) if path.starts_with("/api/monitors/") => {
            let parts: Vec<_> = path
                .trim_start_matches("/api/monitors/")
                .split('/')
                .collect();
            if parts.len() == 2 && parts[1] == "songs" {
                monitor_result(page_query.and_then(|q| runtime.monitors.song_page(parts[0], &q)))
            } else if parts.len() == 2 && parts[1] == "history" {
                monitor_result(runtime.monitors.history(parts[0]))
            } else {
                error_response(StatusCode::NOT_FOUND, "未知监控接口")
            }
        }
        (Method::DELETE, path) if path.starts_with("/api/monitors/") => {
            let id = path.trim_start_matches("/api/monitors/");
            monitor_result(
                runtime
                    .monitors
                    .delete(id)
                    .await
                    .map(|_| json!({"ok":true})),
            )
        }
        (Method::PATCH, path) if path.starts_with("/api/monitors/") => {
            let id = path.trim_start_matches("/api/monitors/");
            match read_json(request).await.and_then(|v| {
                serde_json::from_value::<crate::monitor::MonitorInput>(v).map_err(|e| e.to_string())
            }) {
                Ok(input) => monitor_result(
                    runtime
                        .monitors
                        .save(Some(id), input)
                        .await
                        .map(|m| json!(m)),
                ),
                Err(error) => monitor_result(Err(error)),
            }
        }
        (Method::POST, path) if path.starts_with("/api/monitors/") => {
            let parts: Vec<_> = path
                .trim_start_matches("/api/monitors/")
                .split('/')
                .collect();
            if parts.len() == 2 && parts[1] == "check" {
                monitor_result(
                    runtime
                        .monitors
                        .request_check(parts[0])
                        .await
                        .map(|_| json!({"ok":true})),
                )
            } else if parts.len() == 2 && parts[1] == "decisions" {
                match read_json(request).await.and_then(|v| {
                    serde_json::from_value::<crate::monitor::BatchDecision>(v)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(input) => monitor_result(
                        runtime
                            .monitors
                            .decide_batch(&runtime, parts[0], input)
                            .await
                            .map(|count| json!({"ok":true,"count":count})),
                    ),
                    Err(error) => monitor_result(Err(error)),
                }
            } else {
                error_response(StatusCode::NOT_FOUND, "未知监控操作")
            }
        }
        (Method::POST, path) if path.starts_with("/api/library/songs/") => {
            let mid = path.trim_start_matches("/api/library/songs/");
            match read_json(request).await {
                Ok(value) => monitor_result(
                    runtime
                        .monitors
                        .decide(
                            &runtime,
                            mid,
                            value["action"].as_str().unwrap_or(""),
                            value["path"].as_str().map(str::to_string),
                            value["monitorId"].as_str(),
                        )
                        .await
                        .map(|_| json!({"ok":true})),
                ),
                Err(error) => monitor_result(Err(error)),
            }
        }
        (Method::GET, "/api/tasks") => json_response(StatusCode::OK, json!(service.load_tasks())),
        (Method::GET, "/api/queue") => {
            json_response(StatusCode::OK, json!(runtime.engine.queue.status()))
        }
        (Method::GET, "/api/events") => event_stream(runtime),
        (Method::GET, "/api/settings") => json_response(
            StatusCode::OK,
            json!(runtime.environment.settings_snapshot()),
        ),
        (Method::GET, "/api/settings/default-download-dir") => json_response(
            StatusCode::OK,
            json!(runtime.environment.default_download_dir()),
        ),
        (Method::PATCH, "/api/settings") => match read_json(request).await {
            Ok(value) => match serde_json::from_value::<SettingsPatch>(value) {
                Ok(patch) => match runtime.patch_settings(patch) {
                    Ok(saved) => json_response(StatusCode::OK, json!(saved)),
                    Err(SettingsPatchError::Conflict { fields, snapshot }) => json_response(
                        StatusCode::CONFLICT,
                        json!({
                            "error": "设置已被其他页面更新",
                            "fields": fields,
                            "snapshot": snapshot,
                        }),
                    ),
                    Err(SettingsPatchError::Invalid(error)) => {
                        error_response(StatusCode::BAD_REQUEST, error)
                    }
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            },
            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
        },
        (Method::POST, path) if path.starts_with("/api/music/") => {
            let action = path.trim_start_matches("/api/music/");
            match read_json(request).await {
                Ok(value) => match serde_json::from_value::<MusicRequest>(value) {
                    Ok(input) => {
                        match music::execute(
                            action,
                            input,
                            &runtime.environment.artist_separator(),
                            runtime.login_store.as_ref(),
                            runtime.netease_store.as_ref(),
                            runtime.kugou_store.as_ref(),
                        )
                        .await
                        {
                            Ok(result) => json_response(StatusCode::OK, result),
                            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                        }
                    }
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::POST, "/api/login/kugou") => {
            #[derive(Deserialize)]
            struct Input {
                action: String,
                #[serde(default)]
                id: String,
                credentials: Option<hotdownloader_core::platforms::kugou::login::ManualCredentials>,
            }
            match read_json(request)
                .await
                .and_then(|v| serde_json::from_value::<Input>(v).map_err(|e| e.to_string()))
            {
                Ok(input) => match hotdownloader_core::platforms::kugou::login::execute(
                    &runtime.kugou_store,
                    &input.action,
                    &input.id,
                    input.credentials,
                )
                .await
                {
                    Ok(value) => json_response(StatusCode::OK, value),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::POST, "/api/login/netease") => {
            #[derive(Deserialize)]
            struct Input {
                action: String,
                #[serde(default)]
                id: String,
                credentials:
                    Option<hotdownloader_core::platforms::netease::login::ManualCredentials>,
            }
            match read_json(request)
                .await
                .and_then(|v| serde_json::from_value::<Input>(v).map_err(|e| e.to_string()))
            {
                Ok(input) => match hotdownloader_core::platforms::netease::login::execute(
                    &runtime.netease_store,
                    &input.action,
                    &input.id,
                    input.credentials,
                )
                .await
                {
                    Ok(value) => json_response(StatusCode::OK, value),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::GET, "/api/login/status") => {
            let result = qq_login::get_login_status(runtime.login_store.as_ref()).await;
            legacy_json_result(result)
        }
        (Method::POST, "/api/login/session") => {
            #[derive(Deserialize)]
            struct Input {
                platform: String,
                #[serde(default)]
                refresh: bool,
            }
            match read_json(request).await.and_then(|value| {
                serde_json::from_value::<Input>(value).map_err(|error| error.to_string())
            }) {
                Ok(input) => match input.platform.parse() {
                    Ok(platform) => match hotdownloader_core::platforms::login_status::check(
                        platform,
                        input.refresh,
                        runtime.login_store.as_ref(),
                        runtime.netease_store.as_ref(),
                        runtime.kugou_store.as_ref(),
                    )
                    .await
                    {
                        Ok(status) => json_response(StatusCode::OK, json!(status)),
                        Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                    },
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::POST, "/api/login/qr") => {
            let store: Arc<dyn LoginCredentialStore> = runtime.login_store.clone();
            legacy_json_result(qq_login::create_qr_login(store).await)
        }
        (Method::POST, "/api/login/logout") => {
            match qq_login::logout(runtime.login_store.as_ref()).await {
                Ok(()) => json_response(StatusCode::OK, json!({ "ok": true })),
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::POST, "/api/login/manual") => match read_json(request).await {
            Ok(value) => match serde_json::from_value::<ManualLoginRequest>(value) {
                Ok(input) => legacy_json_result(
                    qq_login::login_with_uin_authst(
                        runtime.login_store.as_ref(),
                        input.uin,
                        input.authst,
                        input.refresh_token,
                        input.refresh_key,
                        input.access_token,
                        input.openid,
                    )
                    .await,
                ),
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            },
            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
        },
        (Method::GET, path) if path.starts_with("/api/login/qr/") => {
            let id = path.trim_start_matches("/api/login/qr/");
            if id.is_empty() || id.contains('/') {
                error_response(StatusCode::NOT_FOUND, "未知二维码会话")
            } else {
                legacy_json_result(qq_login::check_qr_login(id.to_string()).await)
            }
        }
        (Method::POST, "/api/tasks") => match read_json(request).await {
            Ok(value) => match serde_json::from_value::<CreateTaskRequest>(value) {
                Ok(input) => match service.create_download_task(input).await {
                    Ok(result) => json_response(StatusCode::OK, json!(result)),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            },
            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
        },
        (Method::POST, "/api/tasks/batch") => match read_json(request).await {
            Ok(value) => match serde_json::from_value::<Vec<CreateTaskRequest>>(value) {
                Ok(input) => match service.create_download_tasks(input).await {
                    Ok(result) => json_response(StatusCode::OK, json!(result)),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            },
            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
        },
        (Method::POST, "/api/tasks/remove") => match read_json(request).await {
            Ok(value) => match serde_json::from_value::<BatchRemoveRequest>(value) {
                Ok(input) => match service
                    .remove_tasks(input.task_ids, input.delete_file)
                    .await
                {
                    Ok(result) => json_response(StatusCode::OK, json!(result)),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            },
            Err(error) => error_response(StatusCode::BAD_REQUEST, error),
        },
        (Method::POST, "/api/tasks/control") => {
            let result = read_json(request).await.and_then(|value| {
                serde_json::from_value::<hotdownloader_core::task::contract::BatchControlRequest>(
                    value,
                )
                .map_err(|error| error.to_string())
            });
            match result {
                Ok(input) => match service.control_tasks(input).await {
                    Ok(value) => json_response(StatusCode::OK, json!(value)),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                },
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::POST, path) if path == "/api/queue/pause" || path == "/api/queue/resume" => {
            match service
                .control_queue(path.trim_start_matches("/api/queue/"))
                .await
            {
                Ok(value) => json_response(StatusCode::OK, json!(value)),
                Err(error) => error_response(StatusCode::BAD_REQUEST, error),
            }
        }
        (Method::POST, path) if path.starts_with("/api/tasks/") => {
            let parts: Vec<_> = path.trim_start_matches("/api/tasks/").split('/').collect();
            if parts.len() != 2 || parts[0].is_empty() {
                error_response(StatusCode::NOT_FOUND, "未知任务操作")
            } else {
                let id = parts[0].to_string();
                let action = parts[1];
                let result = match action {
                    "pause" => service.pause_task(id).await.map(|_| json!({ "ok": true })),
                    "resume" => service.resume_task(id).await.map(|_| json!({ "ok": true })),
                    "retry" => {
                        match read_optional_json(request).await.and_then(|value| {
                            serde_json::from_value::<RetryRequest>(value)
                                .map_err(|error| error.to_string())
                        }) {
                            Ok(input) => service
                                .retry_task_with_quality(id, input.quality)
                                .await
                                .map(|retried| json!({ "retried": retried })),
                            Err(error) => Err(error),
                        }
                    }
                    "cancel" | "remove" => {
                        let options = read_optional_json(request).await.and_then(|body| {
                            serde_json::from_value::<DeleteRequest>(body)
                                .map_err(|error| error.to_string())
                        });
                        match options {
                            Ok(options) if action == "cancel" => service
                                .cancel_task(id, options.delete_file)
                                .await
                                .map(|_| json!({ "ok": true })),
                            Ok(options) => service
                                .remove_task(id, options.delete_file)
                                .await
                                .map(|_| json!({ "ok": true })),
                            Err(error) => Err(error),
                        }
                    }
                    _ => Err("未知任务操作".into()),
                };
                match result {
                    Ok(value) => json_response(StatusCode::OK, value),
                    Err(error) => error_response(StatusCode::BAD_REQUEST, error),
                }
            }
        }
        _ => error_response(StatusCode::NOT_FOUND, "未知 API 路径"),
    };
    Ok(response)
}

fn monitor_result(result: Result<Value, String>) -> Response<HttpBody> {
    match result {
        Ok(value) => json_response(StatusCode::OK, value),
        Err(error) => error_response(StatusCode::BAD_REQUEST, error),
    }
}

/// 共享登录接口沿用现有客户端的 JSON 字符串返回值；HTTP 层将其变成 JSON 响应体。
fn legacy_json_result(result: Result<String, String>) -> Response<HttpBody> {
    match result {
        Ok(value) => match serde_json::from_str(&value) {
            Ok(value) => json_response(StatusCode::OK, value),
            Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        },
        Err(error) => error_response(StatusCode::BAD_REQUEST, error),
    }
}
