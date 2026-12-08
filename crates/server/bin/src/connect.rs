//! Remote connectivity endpoints (see [`gono_server_connect`] and `docs/connect-protocol.md`).
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /gono/v1/connect` | The discovery document. Anonymous. |
//! | `POST /gono/v1/login` | Starts a device registration. Anonymous; limited per client address like Login Flow v2. |
//! | `POST /gono/v1/login/poll` | `202` while pending, the device's credential once its proof holds. |
//! | `POST /gono/v1/login/wechat` | A phone app's WeChat login grants its registration ([`crate::wechat::app_login`]). |
//! | `GET /gono/v1/ws` (WebSocket upgrade) | The control channel, authenticated with the device's app password. |
//! | `DELETE /gono/v1/device` | Signs the device out (no tombstone). |
//!
//! The routes exist while the account service is on: `server.base_url` is HTTPS (or a
//! loopback host). The control channel (`/gono/v1/ws`) needs remote access as well, that is
//! the relay; without it remote products are refused at registration. The browser pages that
//! grant a registration are the Login Flow v2 pages ([`crate::login_flow`]).
//!
//! A control connection: the upgrade is authenticated like WebDAV (Basic with the app password,
//! the shared limiter of failures); the `challenge` frame follows at once; `hello` must arrive
//! within [`limits::HELLO_TIMEOUT_SECS`]; then frames go between the socket and the
//! [`Session`]. Every [`limits::PING_INTERVAL_SECS`] the server checks the device
//! ([`Session::check`]) and pings; a device that has sent nothing since the previous ping is
//! disconnected.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use gono_protocol::connect::{LoginStart, PollRequest, close, limits};
use gono_server_connect::{Connect, DeviceLogin, Outgoing, Session};
use gono_server_core::{audit::Actor, db};

use crate::{
    app::{AppState, authenticate},
    client_ip::client_ip,
};

/// How long a close frame may take to send.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn json(status: u16, value: &serde_json::Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, serde_json::to_vec(value).unwrap_or_default()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn bad_request(message: &str) -> Response {
    json(
        400,
        &serde_json::json!({ "error": "bad_request", "message": message }),
    )
}

pub(crate) fn connect_of(state: &AppState) -> Result<Arc<Connect>, Box<Response>> {
    state
        .connect
        .clone()
        .ok_or_else(|| Box::new(StatusCode::NOT_FOUND.into_response()))
}

/// `GET /gono/v1/connect`.
pub async fn discovery(State(state): State<AppState>) -> Response {
    match connect_of(&state) {
        Ok(connect) => json(
            200,
            &serde_json::to_value(connect.discovery()).unwrap_or_default(),
        ),
        Err(response) => *response,
    }
}

/// `POST /gono/v1/login`.
pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let connect = match connect_of(&state) {
        Ok(connect) => connect,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    if let Some(wait) = state.flow_starts.check(client) {
        let mut response = json(429, &serde_json::json!({ "error": "rate_limited" }));
        if let Ok(value) = HeaderValue::from_str(&wait.as_secs().max(1).to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    // Every start costs one token of this client's bucket, as for Login Flow v2.
    state.flow_starts.record_failure(client);
    if body.len() > limits::MAX_FRAME_BYTES {
        return bad_request("the body is too large");
    }
    let start: LoginStart = match serde_json::from_slice(&body) {
        Ok(start) => start,
        Err(_) => return bad_request("expected a registration request"),
    };
    let (status, mut body) = connect.start_login(start, db::unix_now()).await;
    // The phone apps that may sign in with WeChat's login (protocol 4.6).
    if status == 200
        && let Some(wechat) = &state.wechat
        && !wechat.mobile_app_ids().is_empty()
    {
        body["wechat"] = serde_json::json!({ "apps": wechat.mobile_app_ids() });
    }
    json(status, &body)
}

/// `POST /gono/v1/login/poll`.
pub async fn poll(State(state): State<AppState>, body: Bytes) -> Response {
    let connect = match connect_of(&state) {
        Ok(connect) => connect,
        Err(response) => return *response,
    };
    if body.len() > limits::MAX_FRAME_BYTES {
        return bad_request("the body is too large");
    }
    let poll: PollRequest = match serde_json::from_slice(&body) {
        Ok(poll) => poll,
        Err(_) => return bad_request("expected a poll request"),
    };
    let (status, body) = connect.poll_login(poll, db::unix_now()).await;
    json(status, &body)
}

/// The device an authenticated request comes from, or the answer that refuses it.
pub(crate) async fn device_login(
    state: &AppState,
    connect: &Connect,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<DeviceLogin, Box<Response>> {
    let identity = authenticate(state, peer, headers)
        .await
        .map_err(|rejection| Box::new(rejection.into_response()))?;
    let Some(app_password_id) = identity.app_password_id else {
        return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
    };
    let device = match connect.device_for(app_password_id).await {
        Ok(Some(device)) => device,
        Ok(None) => return Err(Box::new(StatusCode::FORBIDDEN.into_response())),
        Err(err) => {
            tracing::error!(error = %err, "cannot read the device directory");
            return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()));
        }
    };
    Ok(DeviceLogin {
        user_id: identity.user_id,
        username: identity.username.as_str().to_owned(),
        display_name: identity.display_name.clone(),
        device,
        client_ip: client_ip(peer.ip(), headers, &state.trusted_proxies),
    })
}

/// `DELETE /gono/v1/device`.
pub async fn sign_out(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let connect = match connect_of(&state) {
        Ok(connect) => connect,
        Err(response) => return *response,
    };
    let login = match device_login(&state, &connect, peer, &headers).await {
        Ok(login) => login,
        Err(response) => return *response,
    };
    match connect.sign_out(&login.device, Actor::Device).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "cannot sign a device out");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

/// `GET /gono/v1/ws`.
pub async fn websocket(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let connect = match connect_of(&state) {
        Ok(connect) => connect,
        Err(response) => return *response,
    };
    let login = match device_login(&state, &connect, peer, &headers).await {
        Ok(login) => login,
        Err(response) => return *response,
    };
    // A licence-only product has no control channel (`gono_server_core::products`).
    if !state.products.is_remote(&login.device.product) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade
        .max_message_size(limits::MAX_FRAME_BYTES)
        .max_frame_size(limits::MAX_FRAME_BYTES)
        .on_upgrade(move |socket| serve(socket, connect, login))
}

/// One control connection, from the challenge to the close.
async fn serve(mut socket: WebSocket, connect: Arc<Connect>, login: DeviceLogin) {
    let client = login.client_ip;
    let (handshake, challenge) = connect.challenge();
    if !send_within(&mut socket, Message::text(challenge), CLOSE_TIMEOUT).await {
        return;
    }
    let hello = tokio::time::timeout(
        Duration::from_secs(limits::HELLO_TIMEOUT_SECS),
        read_text(&mut socket),
    )
    .await;
    let hello = match hello {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(_) => {
            close_with(&mut socket, close::TIMED_OUT, "no hello").await;
            return;
        }
    };
    let (session, welcome) = match connect.hello(handshake, login, &hello).await {
        Ok(opened) => opened,
        Err(refusal) => {
            tracing::info!(
                %client,
                code = refusal.code,
                reason = refusal.reason,
                "device control connection refused at the handshake"
            );
            if send_within(&mut socket, Message::text(refusal.frame), CLOSE_TIMEOUT).await {
                close_with(&mut socket, refusal.code, refusal.reason).await;
            }
            return;
        }
    };
    if !send_within(&mut socket, Message::text(welcome), CLOSE_TIMEOUT).await {
        return;
    }
    let ended = stream(&mut socket, session, client).await;
    tracing::debug!(%client, reason = ended, "device control connection ended");
}

/// The next text frame, skipping pings and pongs; `None` when the connection ended or the
/// device sent something else.
async fn read_text(socket: &mut WebSocket) -> Option<String> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(text))) => return Some(text.as_str().to_owned()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Binary(_))) => {
                close_with(socket, close::PROTOCOL, "text frames only").await;
                return None;
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
        }
    }
}

/// Moves frames until the connection ends; returns why it ended.
async fn stream(socket: &mut WebSocket, mut session: Session, client: IpAddr) -> &'static str {
    let interval = Duration::from_secs(limits::PING_INTERVAL_SECS);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut awaiting = false;
    loop {
        tokio::select! {
            frame = socket.recv() => {
                awaiting = false;
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        let reply = session.handle(text.as_str()).await;
                        if let Some(text) = reply.text
                            && !send_within(socket, Message::text(text), interval).await
                        {
                            return "send failed or timed out";
                        }
                        if let Some((code, reason)) = reply.close {
                            close_with(socket, code, reason).await;
                            return reason;
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Binary(_))) => {
                        close_with(socket, close::PROTOCOL, "text frames only").await;
                        return "binary frame";
                    }
                    Some(Ok(Message::Close(_))) | None => return "closed by the device",
                    Some(Err(err)) if too_large(&err) => {
                        close_with(socket, 1009, "frame too large").await;
                        return "frame too large";
                    }
                    Some(Err(_)) => return "connection broke",
                }
            }
            outgoing = session.next_outgoing() => match outgoing {
                Outgoing::Text(text) => {
                    if !send_within(socket, Message::text(text), interval).await {
                        return "send failed or timed out";
                    }
                }
                Outgoing::Close(code, reason) => {
                    tracing::info!(%client, code, reason, "closing a device control connection");
                    close_with(socket, code, reason).await;
                    return reason;
                }
            },
            _ = ping.tick() => {
                if awaiting {
                    close_with(socket, close::TIMED_OUT, "ping timeout").await;
                    return "no answer to ping";
                }
                if let Some((code, reason)) = session.check().await {
                    close_with(socket, code, reason).await;
                    return reason;
                }
                if !send_within(socket, Message::Ping(Bytes::new()), interval).await {
                    return "send failed or timed out";
                }
                awaiting = true;
            }
        }
    }
}

/// Whether a read failed because the device sent a frame or message over the limit.
fn too_large(err: &axum::Error) -> bool {
    std::error::Error::source(err)
        .and_then(|source| source.downcast_ref::<tungstenite::Error>())
        .is_some_and(|err| matches!(err, tungstenite::Error::Capacity(_)))
}

/// Sends a close frame (best effort).
async fn close_with(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    send_within(socket, Message::Close(Some(frame)), CLOSE_TIMEOUT).await;
}

/// Sends a frame, giving up after `limit`: a device that stopped reading must not hold the
/// connection task up.
async fn send_within(socket: &mut WebSocket, message: Message, limit: Duration) -> bool {
    matches!(
        tokio::time::timeout(limit, socket.send(message)).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use futures_util::{SinkExt as _, StreamExt as _};
    use gono_protocol::connect::{
        ClientMessage, LoginStarted, Registered, ServerMessage, Signed, Statement,
        message::{HelloMessage, Purpose, SettingsChange},
        paths,
        statement::{Hello, Login},
    };
    use gono_server_connect::ConnectConfig;
    use gono_server_core::{
        Username, db,
        devices::{self, EndpointId, RevokedBy},
        login_flows,
        storage::DataLayout,
        users::{self, NewUser},
        web_sessions,
    };
    use gono_server_nextcloud::chunking::ChunkedUploads;
    use http_body_util::BodyExt as _;
    use iroh_base::SecretKey;
    use secrecy::ExposeSecret as _;
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest as _};
    use tower::ServiceExt as _;
    use url::Url;

    use super::*;
    use crate::{auth::Authenticator, ratelimit::RateLimiter, web::Web};

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    struct Fixture {
        _dir: tempfile::TempDir,
        state: AppState,
        address: SocketAddr,
        alice: i64,
    }

    async fn fixture(two_factor: bool) -> Fixture {
        fixture_with(two_factor, true).await
    }

    /// Alice with or without two-step verification, on a server with
    /// `connect.require_two_factor` set to `require_two_factor`.
    async fn fixture_with(two_factor: bool, require_two_factor: bool) -> Fixture {
        fixture_on(two_factor, require_two_factor, true).await
    }

    /// As [`fixture_with`], on a server with the relay (remote access) or without it (the
    /// account service only).
    async fn fixture_on(two_factor: bool, require_two_factor: bool, relay: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let layout = DataLayout::new(dir.path().join("data"));
        layout.create().unwrap();
        let pool = db::testing::database(dir.path()).await;
        let username = Username::new("alice").unwrap();
        let alice = users::create(
            &pool,
            &NewUser {
                username: &username,
                display_name: "Alice",
                password_hash: "x",
                is_admin: false,
                services: gono_server_core::services::Services::ALL,
            },
            |id| layout.create_user(id),
        )
        .await
        .unwrap();
        if two_factor {
            sqlx::query(
                "INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (?, x'00', 0)",
            )
            .bind(alice)
            .execute(&pool)
            .await
            .unwrap();
        }
        let meta = gono_server_core::meta::MetaStore::new(pool.clone());
        let dav = crate::commands::serve::dav_service(Duration::from_secs(600), layout, meta, None)
            .await
            .unwrap();
        let uploads = ChunkedUploads::new(
            dav.fs().clone(),
            gono_server_core::locks::LockStore::new(pool.clone()),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base_url = Url::parse(&format!("http://{address}")).unwrap();
        let connect = Connect::new(
            pool.clone(),
            ConnectConfig {
                base_url: base_url.clone(),
                relay_url: relay.then(|| "https://relay.example.com".parse().unwrap()),
                require_two_factor,
                products: Arc::new(gono_server_core::products::testing()),
            },
        )
        .await
        .unwrap();
        tokio::spawn(Arc::clone(&connect).run());
        let limiter = Arc::new(RateLimiter::new());
        let state = AppState {
            db: pool.clone(),
            plugins: Default::default(),
            auth: Arc::new(Authenticator::new(pool.clone(), limiter.clone())),
            dav,
            uploads,
            web: Arc::new(Web::new(pool, limiter, &base_url)),
            base_url: Arc::new(base_url),
            flow_starts: Arc::new(RateLimiter::new()),
            trusted_proxies: Arc::new(Vec::new()),
            push: None,
            admin: None,
            files: None,
            connect: Some(connect),
            s3: None,
            mailer: None,
            wechat: None,
            oauth: None,
            terms_url: None,
            restores: Default::default(),
            code_sign_in: None,
            code_attempts: Default::default(),
            products: Arc::new(gono_server_core::products::testing()),
            pages: None,
            billing_retention_years: 10,
            metering: None,
            licences: None,
        };
        let app = crate::app::router(state.clone());
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Fixture {
            _dir: dir,
            state,
            address,
            alice,
        }
    }

    impl Fixture {
        fn origin(&self) -> String {
            format!("http://{}", self.address)
        }

        async fn send(
            &self,
            method: &str,
            uri: &str,
            headers: &[(&str, &str)],
            body: String,
        ) -> (StatusCode, String) {
            let (status, _, body) = self.exchange(method, uri, headers, body).await;
            (status, body)
        }

        /// As [`Fixture::send`], with the answer's headers.
        async fn exchange(
            &self,
            method: &str,
            uri: &str,
            headers: &[(&str, &str)],
            body: String,
        ) -> (StatusCode, HeaderMap, String) {
            let mut request = Request::builder().method(method).uri(uri);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let mut request = request.body(Body::from(body)).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 7], 4000))));
            let response = crate::app::router(self.state.clone())
                .oneshot(request)
                .await
                .unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, headers, String::from_utf8_lossy(&body).into_owned())
        }

        /// A request without a body, authenticated with `authorization`.
        async fn call(
            &self,
            method: &str,
            path: String,
            authorization: String,
        ) -> (StatusCode, String) {
            self.send(
                method,
                &path,
                &[("Authorization", &authorization)],
                String::new(),
            )
            .await
        }

        /// Starts a registration of `key` as a Example Remote device; returns the answer and the
        /// login token.
        async fn start(&self, key: &SecretKey, name: &str) -> (LoginStarted, String) {
            self.start_as(key, name, "example-remote").await
        }

        /// Starts a registration of `key` as a device of `product`.
        async fn start_as(
            &self,
            key: &SecretKey,
            name: &str,
            product: &str,
        ) -> (LoginStarted, String) {
            let body = serde_json::json!({
                "endpoint_id": DeviceIdOf(key).hex(),
                "product": product,
                "platform": "windows",
                "name": name,
            });
            let (status, body) = self.send("POST", paths::LOGIN, &[], body.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let started: LoginStarted = serde_json::from_str(&body).unwrap();
            let token = started.login_url.rsplit('/').next().unwrap().to_owned();
            (started, token)
        }

        async fn poll(&self, key: &SecretKey, started: &LoginStarted) -> (StatusCode, String) {
            let proof = Signed::sign(
                &Statement::Login(Login {
                    server: self.origin(),
                    endpoint_id: key.public().into(),
                    challenge: started.challenge.clone(),
                }),
                key,
            );
            let body = serde_json::json!({ "token": started.poll.token, "proof": proof });
            self.send("POST", paths::LOGIN_POLL, &[], body.to_string())
                .await
        }

        /// Registers `key` as a Example Remote device, granting the flow directly, and returns its
        /// app password.
        async fn register(&self, key: &SecretKey, name: &str) -> String {
            self.register_as(key, name, "example-remote").await
        }

        /// Registers `key` as a device of `product`, granting the flow directly.
        async fn register_as(&self, key: &SecretKey, name: &str, product: &str) -> String {
            let (started, token) = self.start_as(key, name, product).await;
            let flow = login_flows::find(&self.state.db, &token, db::unix_now())
                .await
                .unwrap()
                .unwrap();
            login_flows::grant(&self.state.db, flow.id, self.alice, None, db::unix_now())
                .await
                .unwrap();
            let (status, body) = self.poll(key, &started).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let registered: Registered = serde_json::from_str(&body).unwrap();
            registered.app_password
        }

        /// Opens the control channel of `key`; returns the socket after the welcome.
        async fn open(&self, key: &SecretKey, app_password: &str) -> (Client, ServerMessage) {
            let mut request = format!("ws://{}{}", self.address, paths::WEBSOCKET)
                .into_client_request()
                .unwrap();
            let credentials = STANDARD.encode(format!("alice:{app_password}"));
            request.headers_mut().insert(
                "authorization",
                format!("Basic {credentials}").parse().unwrap(),
            );
            let (mut client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            let ServerMessage::Challenge { nonce, .. } = next(&mut client).await else {
                panic!("expected a challenge");
            };
            let hello = ClientMessage::Hello(HelloMessage {
                proof: Signed::sign(
                    &Statement::Hello(Hello {
                        server: self.origin(),
                        account: "alice".to_owned(),
                        endpoint_id: key.public().into(),
                        nonce,
                    }),
                    key,
                ),
                since: 0,
                version: "1.0.0".to_owned(),
                features: Vec::new(),
                settings: Some(SettingsChange {
                    accept_remote: Some(true),
                    services: Some(vec!["example/1".to_owned()]),
                    ..SettingsChange::default()
                }),
            });
            client
                .send(tungstenite::Message::text(
                    serde_json::to_string(&hello).unwrap(),
                ))
                .await
                .unwrap();
            let welcome = next(&mut client).await;
            (client, welcome)
        }
    }

    struct DeviceIdOf<'a>(&'a SecretKey);

    impl DeviceIdOf<'_> {
        fn hex(&self) -> String {
            gono_protocol::connect::DeviceId::from(self.0.public()).to_hex()
        }
    }

    async fn next(client: &mut Client) -> ServerMessage {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("a frame within the timeout")
                .expect("the connection is open")
                .unwrap();
            if let tungstenite::Message::Text(text) = frame {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    }

    /// Skips frames until one matches `wanted`.
    async fn expect(client: &mut Client, wanted: impl Fn(&ServerMessage) -> bool) -> ServerMessage {
        loop {
            let message = next(client).await;
            if wanted(&message) {
                return message;
            }
        }
    }

    /// The close code of the connection's end.
    async fn closed(client: &mut Client) -> Option<u16> {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("the close within the timeout")
            {
                Some(Ok(tungstenite::Message::Close(frame))) => {
                    return frame.map(|frame| u16::from(frame.code));
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return None,
            }
        }
    }

    fn key(seed: u8) -> SecretKey {
        SecretKey::from_bytes(&[seed; 32])
    }

    #[tokio::test]
    async fn devices_register_and_reach_each_other_over_the_control_channel() {
        let f = fixture(true).await;
        let (status, body) = f.send("GET", paths::DISCOVERY, &[], String::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"two_factor_required\":true"), "{body}");

        let home_password = f.register(&key(1), "Home PC").await;
        let phone_password = f.register(&key(2), "Phone").await;
        let (mut home, welcome) = f.open(&key(1), &home_password).await;
        assert!(
            matches!(welcome, ServerMessage::Welcome(ref w) if w.account.remote_access),
            "{welcome:?}"
        );
        let (mut phone, _) = f.open(&key(2), &phone_password).await;
        assert!(matches!(
            next(&mut home).await,
            ServerMessage::DeviceUpdated { .. }
        ));

        let target = gono_protocol::connect::DeviceId::from(key(1).public());
        let connect = ClientMessage::Connect {
            id: 1,
            target,
            service: "example/1".to_owned(),
            purpose: Purpose::Session,
            request_id: None,
        };
        phone
            .send(tungstenite::Message::text(
                serde_json::to_string(&connect).unwrap(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            next(&mut phone).await,
            ServerMessage::Result { id: 1, .. }
        ));
        assert!(matches!(
            next(&mut home).await,
            ServerMessage::Incoming { .. }
        ));

        // Revoking the phone closes its channel and tells the home PC.
        devices::revoke(
            &f.state.db,
            &f.state.products,
            f.alice,
            &[EndpointId(*key(2).public().as_bytes())],
            RevokedBy::AccountPage,
            None,
            db::unix_now(),
        )
        .await
        .unwrap();
        f.state.connect.as_ref().unwrap().poke();
        assert_eq!(closed(&mut phone).await, Some(close::REVOKED));
        expect(&mut home, |m| {
            matches!(m, ServerMessage::DeviceRevoked { .. })
        })
        .await;

        // The revoked credential no longer upgrades.
        let mut request = format!("ws://{}{}", f.address, paths::WEBSOCKET)
            .into_client_request()
            .unwrap();
        let credentials = STANDARD.encode(format!("alice:{phone_password}"));
        request.headers_mut().insert(
            "authorization",
            format!("Basic {credentials}").parse().unwrap(),
        );
        assert!(tokio_tungstenite::connect_async(request).await.is_err());
    }

    #[tokio::test]
    async fn an_app_password_without_a_device_is_refused_and_signing_out_works() {
        let f = fixture(true).await;
        let (_, other) = gono_server_core::app_passwords::create(
            &f.state.db,
            f.alice,
            "desktop",
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        let basic =
            |password: &str| format!("Basic {}", STANDARD.encode(format!("alice:{password}")));
        let (status, _) = f
            .send(
                "DELETE",
                paths::DEVICE,
                &[("Authorization", &basic(other.expose_secret()))],
                String::new(),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let password = f.register(&key(3), "Laptop").await;
        let (status, _) = f
            .send(
                "DELETE",
                paths::DEVICE,
                &[("Authorization", &basic(&password))],
                String::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // The entry stays, signed out, and the credential is gone.
        let listed = devices::list(&f.state.db, f.alice).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_signed_out());
        let (status, _) = f
            .send(
                "DELETE",
                paths::DEVICE,
                &[("Authorization", &basic(&password))],
                String::new(),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_licence_only_device_has_no_control_channel_and_signs_out() {
        // Without two-step verification on a server that requires it for remote access.
        let f = fixture_with(false, true).await;
        let password = f.register_as(&key(5), "Mac", "example-app").await;
        let mut request = format!("ws://{}{}", f.address, paths::WEBSOCKET)
            .into_client_request()
            .unwrap();
        let basic = format!("Basic {}", STANDARD.encode(format!("alice:{password}")));
        request
            .headers_mut()
            .insert("authorization", basic.parse().unwrap());
        match tokio_tungstenite::connect_async(request).await {
            Err(tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
            other => panic!("{other:?}"),
        }
        let (status, _) = f
            .send(
                "DELETE",
                paths::DEVICE,
                &[("Authorization", &basic)],
                String::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn without_the_relay_licence_only_devices_still_register_and_sign_out() {
        let f = fixture_on(false, true, false).await;
        let (status, body) = f.send("GET", paths::DISCOVERY, &[], String::new()).await;
        assert_eq!(status, StatusCode::OK);
        let discovery: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(discovery["login"].is_string(), "{body}");
        assert!(
            discovery.get("websocket").is_none() && discovery.get("relay_url").is_none(),
            "{body}"
        );

        // A remote product is refused at the start.
        let body = serde_json::json!({
            "endpoint_id": DeviceIdOf(&key(6)).hex(),
            "product": "example-remote",
            "platform": "windows",
            "name": "PC",
        });
        let (status, body) = f.send("POST", paths::LOGIN, &[], body.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("not_offered"), "{body}");

        let password = f.register_as(&key(7), "Mac", "example-app").await;
        let basic = format!("Basic {}", STANDARD.encode(format!("alice:{password}")));
        // No control channel at all.
        let (status, _) = f
            .send(
                "GET",
                paths::WEBSOCKET,
                &[("Authorization", &basic)],
                String::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = f
            .send(
                "DELETE",
                paths::DEVICE,
                &[("Authorization", &basic)],
                String::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    /// The account API on a server without the relay, as Example App uses it.
    #[tokio::test]
    async fn the_account_api_issues_licences_by_seat_and_removes_devices() {
        use gono_protocol::account::{
            AccountInfo, IssuedLicence, TooManyDevices, licence::split, paths as account,
        };
        use gono_server_core::{
            audit::Actor,
            entitlements::{self, LicenceSettings, NewGrant, Source},
            licence::LicenceKey,
        };

        let mut f = fixture_on(false, true, false).await;
        f.state.licences = Some(Arc::new(crate::account_api::Licences {
            key: LicenceKey::from_seed("test-1", &[42; 32]),
            settings: LicenceSettings {
                issuer: f.origin(),
                lifetime: 30 * 86_400,
                renew_after: 7 * 86_400,
                grace: 0,
            },
        }));
        let first = f.register_as(&key(1), "Mac", "example-app").await;
        let second = f.register_as(&key(2), "PC", "example-app").await;
        let basic =
            |password: &str| format!("Basic {}", STANDARD.encode(format!("alice:{password}")));
        let (first, second) = (basic(&first), basic(&second));

        // Credentials are required.
        let (status, _) = f.send("GET", account::ACCOUNT, &[], String::new()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // No entitlement yet.
        let (status, body) = f
            .call("GET", account::ACCOUNT.to_owned(), first.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let info: AccountInfo = serde_json::from_str(&body).unwrap();
        assert_eq!(info.username, "alice");
        assert_eq!(info.product, "example-app");
        assert_eq!(info.entitlement, None);
        assert_eq!((info.seats.taken, info.seats.limit), (0, 5));
        assert_eq!(info.devices.len(), 2);
        assert!(info.devices[0].this_device && !info.devices[1].this_device);
        assert!(info.devices[0].last_seen_at.is_some(), "the call was seen");
        assert!(info.licences_offered);
        assert_eq!(info.licence, None);
        let storage = info.storage.unwrap();
        assert_eq!((storage.quota, storage.read_only), (None, false));
        let (status, body) = f
            .call("POST", account::LICENCE.to_owned(), first.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("not_entitled"), "{body}");

        // One seat: the first device takes it, the second is refused with the list.
        entitlements::grant(
            &f.state.db,
            &f.state.products,
            f.alice,
            &NewGrant::of(
                f.state.products.find("example-app").unwrap(),
                f.state.products.plan("example-app", "month").unwrap().1,
                Source::Admin,
                Actor::Cli,
            ),
            db::unix_now(),
        )
        .await
        .unwrap();
        entitlements::set_seats(
            &f.state.db,
            &f.state.products,
            f.alice,
            "example-app",
            1,
            Actor::Cli,
            db::unix_now(),
        )
        .await
        .unwrap();
        let (status, body) = f
            .call("POST", account::LICENCE.to_owned(), first.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let issued: IssuedLicence = serde_json::from_str(&body).unwrap();
        assert!(issued.renew_after < issued.expires_at);
        let licence = split(&issued.token).unwrap().licence;
        assert_eq!(licence.issuer, f.origin());
        assert_eq!(licence.device.to_hex(), DeviceIdOf(&key(1)).hex());
        assert_eq!(licence.expires_at, issued.expires_at);
        let (status, body) = f
            .call("POST", account::LICENCE.to_owned(), second.clone())
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let refused: TooManyDevices = serde_json::from_str(&body).unwrap();
        assert_eq!(refused.error, "too_many_devices");
        assert_eq!((refused.seats.taken, refused.seats.limit), (1, 1));
        assert_eq!(refused.devices.len(), 2);
        assert!(refused.devices[0].licensed_until.is_some());
        assert!(refused.devices[1].this_device);

        // The account names this device's token, and its entitlement.
        let (_, body) = f
            .call("GET", account::ACCOUNT.to_owned(), first.clone())
            .await;
        let info: AccountInfo = serde_json::from_str(&body).unwrap();
        assert_eq!(info.licence.as_ref().unwrap().token, issued.token);
        let entitlement = info.entitlement.unwrap();
        assert_eq!(entitlement.plan, "month");
        assert!(entitlement.active);
        assert_eq!((info.seats.taken, info.seats.limit), (1, 1));

        // The second device removes the first, which frees the seat at once.
        let devices = |hex: String| format!("{}/{hex}", account::DEVICES);
        for (target, by) in [
            (DeviceIdOf(&key(2)).hex(), second.clone()),
            ("not-a-key".to_owned(), second.clone()),
            (DeviceIdOf(&key(9)).hex(), second.clone()),
        ] {
            let (status, body) = f.call("DELETE", devices(target), by).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        }
        let (status, _) = f
            .call("DELETE", devices(DeviceIdOf(&key(1)).hex()), second.clone())
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = f
            .call("GET", account::ACCOUNT.to_owned(), first.clone())
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "signed out");
        let (status, body) = f
            .call("POST", account::LICENCE.to_owned(), second.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // A server without [licence] issues none.
        f.state.licences = None;
        let (status, body) = f
            .call("POST", account::LICENCE.to_owned(), second.clone())
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("not_offered"), "{body}");
        let (_, body) = f.call("GET", account::ACCOUNT.to_owned(), second).await;
        let info: AccountInfo = serde_json::from_str(&body).unwrap();
        assert!(!info.licences_offered);
        // Its token is still listed until it expires: devices check it offline.
        assert!(info.licence.is_some());
    }

    /// A device redeems an activation code for its account, once; failures are limited.
    #[tokio::test]
    async fn a_device_redeems_a_code_once_and_failures_are_limited() {
        use gono_protocol::account::{AccountInfo, CodeUsed, RedeemedCode, paths as account};
        use gono_server_core::codes::{self, NewBatch};

        let f = fixture_on(false, true, false).await;
        let password = f.register_as(&key(1), "Mac", "example-app").await;
        let basic = format!("Basic {}", STANDARD.encode(format!("alice:{password}")));
        let (_, made) = codes::create(
            &f.state.db,
            &f.state.products,
            &NewBatch {
                name: "launch",
                product: "example-app",
                plan: "year",
                size: 2,
                actor: Actor::Cli,
            },
            db::unix_now(),
        )
        .await
        .unwrap();
        let redeem = |code: &str| serde_json::json!({ "code": code }).to_string();
        let auth = [("Authorization", basic.as_str())];

        // Credentials are required, and a JSON body of at most 4 KiB.
        let (status, _) = f
            .send("POST", account::REDEEM, &[], redeem(made[0].as_str()))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for body in ["{".to_owned(), redeem(&"A".repeat(5000))] {
            let (status, answer) = f.send("POST", account::REDEEM, &auth, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        }

        // Typed loosely: lower case, without hyphens, O for 0.
        let typed = made[0].as_str().to_ascii_lowercase().replace('0', "o");
        let (status, body) = f.send("POST", account::REDEEM, &auth, redeem(&typed)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let redeemed: RedeemedCode = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (redeemed.product.as_str(), redeemed.plan.as_str()),
            ("example-app", "year")
        );
        assert_eq!(redeemed.entitlement.plan, "year");
        assert!(redeemed.entitlement.active);
        let (_, body) = f
            .call("GET", account::ACCOUNT.to_owned(), basic.clone())
            .await;
        let info: AccountInfo = serde_json::from_str(&body).unwrap();
        assert_eq!(info.entitlement, Some(redeemed.entitlement));

        // Again: used, by this account, which does not count as a failure.
        for _ in 0..12 {
            let (status, body) = f
                .send("POST", account::REDEEM, &auth, redeem(&made[0].grouped()))
                .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            let used: CodeUsed = serde_json::from_str(&body).unwrap();
            assert_eq!(used.error, "code_used");
            assert!(used.by_this_account);
        }

        // Ten wrong codes, malformed or unknown; the eleventh attempt waits, even with a good
        // code.
        for n in 0..10 {
            let typed = if n % 2 == 0 {
                "not a code".to_owned()
            } else {
                codes::Code::generate().grouped()
            };
            let (status, body) = f.send("POST", account::REDEEM, &auth, redeem(&typed)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert!(body.contains("code_invalid"), "{body}");
        }
        let (status, headers, body) = f
            .exchange("POST", account::REDEEM, &auth, redeem(made[1].as_str()))
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert!(body.contains("rate_limited"), "{body}");
        let wait: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=300).contains(&wait), "{wait}");
        assert_eq!(
            codes::look_up(&f.state.db, &made[1])
                .await
                .unwrap()
                .unwrap()
                .redeemed_at,
            None
        );
    }

    #[tokio::test]
    async fn a_frame_over_the_limit_is_closed_with_1009() {
        let f = fixture(true).await;
        let password = f.register(&key(4), "Laptop").await;
        let (mut client, welcome) = f.open(&key(4), &password).await;
        assert!(matches!(welcome, ServerMessage::Welcome(_)), "{welcome:?}");
        let huge = "x".repeat(limits::MAX_FRAME_BYTES + 1);
        let _ = client.send(tungstenite::Message::text(huge)).await;
        assert_eq!(closed(&mut client).await, Some(1009));
    }

    #[tokio::test]
    async fn the_consent_page_names_the_device_and_needs_two_step_verification_if_required() {
        // (two-step verification on the account, connect.require_two_factor)
        for (two_factor, required) in [(false, true), (true, true), (false, false)] {
            let f = fixture_with(two_factor, required).await;
            let (_, discovery) = f.send("GET", paths::DISCOVERY, &[], String::new()).await;
            assert!(
                discovery.contains(&format!("\"two_factor_required\":{required}")),
                "{discovery}"
            );
            let (started, token) = f.start(&key(4), "Work PC").await;
            let session = web_sessions::create(&f.state.db, f.alice, db::unix_now())
                .await
                .unwrap();
            let cookie = format!("gono_session={}", session.expose_secret());
            let page = format!("/login/v2/flow/{token}");
            let (status, body) = f
                .send("GET", &page, &[("Cookie", &cookie)], String::new())
                .await;
            assert_eq!(status, StatusCode::OK);
            let short = gono_protocol::connect::DeviceId::from(key(4).public()).short();
            assert!(body.contains(&short), "{body}");
            assert!(
                body.contains("Example Remote") && body.contains("Windows"),
                "{body}"
            );
            assert!(body.contains("for remote access?"), "{body}");

            let csrf = f.state.web.session_csrf(session.expose_secret());
            let (status, body) = f
                .send(
                    "POST",
                    &page,
                    &[
                        ("Cookie", &cookie),
                        ("Content-Type", "application/x-www-form-urlencoded"),
                    ],
                    format!("action=grant&csrf={csrf}"),
                )
                .await;
            let (poll_status, _) = f.poll(&key(4), &started).await;
            if two_factor || !required {
                assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
                assert_eq!(poll_status, StatusCode::OK);
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert!(body.contains("Two-step verification needed"), "{body}");
                assert_eq!(poll_status, StatusCode::ACCEPTED, "still pending");
            }
        }

        // A licence-only device only signs in, without two-step verification.
        let f = fixture_with(false, true).await;
        let (started, token) = f.start_as(&key(5), "Mac", "example-app").await;
        let session = web_sessions::create(&f.state.db, f.alice, db::unix_now())
            .await
            .unwrap();
        let cookie = format!("gono_session={}", session.expose_secret());
        let page = format!("/login/v2/flow/{token}");
        let (status, body) = f
            .send("GET", &page, &[("Cookie", &cookie)], String::new())
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Example App"), "{body}");
        assert!(body.contains("Add this device to your account?"), "{body}");
        assert!(body.contains("cannot reach your other devices"), "{body}");
        let csrf = f.state.web.session_csrf(session.expose_secret());
        let (status, body) = f
            .send(
                "POST",
                &page,
                &[
                    ("Cookie", &cookie),
                    ("Content-Type", "application/x-www-form-urlencoded"),
                ],
                format!("action=grant&csrf={csrf}"),
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
        assert_eq!(f.poll(&key(5), &started).await.0, StatusCode::OK);
    }

    /// The mini program's AppID and two phone apps' AppIDs of its Open Platform account.
    const MINI: &str = "wxd930ea5d5a258f4f";
    const PHONE: &str = "wx0123456789abcdef";
    const TABLET: &str = "wx1123456789abcdef";

    /// Turns the mini program on in `f` with the phone and tablet apps, Alice's WeChat bound
    /// with its unionid; returns the phone app's fake WeChat API.
    async fn with_apps(f: &mut Fixture) -> Arc<crate::wechat::api::FakeApi> {
        use crate::wechat::{WeChat, api::FakeApi};
        let phone = Arc::new(FakeApi::default());
        let wechat = WeChat::new(
            MINI,
            Url::parse("https://mp.example.cn/q/").unwrap(),
            Arc::new(FakeApi::default()),
            None,
        )
        .with_mobile_app(PHONE, phone.clone())
        .with_mobile_app(TABLET, Arc::new(FakeApi::default()));
        f.state.wechat = Some(Arc::new(wechat));
        gono_server_core::identities::bind(
            &f.state.db,
            f.alice,
            &gono_server_core::identities::Claims::wechat(MINI, "oMiniAlice", Some("oUnionAlice")),
            gono_server_core::identities::How::MiniProgram,
            Actor::MiniProgram,
            None,
            db::unix_now(),
        )
        .await
        .unwrap();
        phone
    }

    impl Fixture {
        /// Sends an app's WeChat login for the registration of `started`.
        async fn wechat_login(
            &self,
            started: &LoginStarted,
            app_id: &str,
            code: &str,
        ) -> (StatusCode, serde_json::Value) {
            let body = serde_json::json!({
                "token": started.poll.token,
                "app_id": app_id,
                "code": code,
            });
            let (status, body) = self
                .send("POST", paths::LOGIN_WECHAT, &[], body.to_string())
                .await;
            (status, serde_json::from_str(&body).unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn a_phone_app_registers_with_wechats_login() {
        let mut f = fixture_with(false, false).await;
        let phone = with_apps(&mut f).await;
        let (started, _) = f.start(&key(10), "My phone").await;
        assert_eq!(
            started.wechat,
            Some(gono_protocol::connect::LoginWeChat {
                apps: vec![PHONE.to_owned(), TABLET.to_owned()],
            })
        );
        assert_eq!(f.poll(&key(10), &started).await.0, StatusCode::ACCEPTED);

        // The phone app's identity is found by the unionid of the mini program's, and bound.
        phone.accept_with_unionid("code-1", "oPhoneAlice", "oUnionAlice");
        let (status, body) = f.wechat_login(&started, PHONE, "code-1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "account": { "username": "alice", "display_name": "Alice" } })
        );
        let (status, body) = f.poll(&key(10), &started).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let registered: Registered = serde_json::from_str(&body).unwrap();
        assert_eq!(registered.username, "alice");
        assert!(
            gono_server_core::identities::find(
                &f.state.db,
                gono_server_core::identities::Provider::WeChat,
                PHONE,
                "oPhoneAlice"
            )
            .await
            .unwrap()
            .is_some()
        );
        // A used registration takes no code.
        phone.accept_with_unionid("code-2", "oPhoneAlice", "oUnionAlice");
        let (status, body) = f.wechat_login(&started, PHONE, "code-2").await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::NOT_FOUND, &"not_found".into())
        );
        assert_eq!(phone.asked(), ["code-1"]);

        // The next registration signs in by the app's own identity.
        let (started, _) = f.start(&key(11), "My phone").await;
        let (status, body) = f.wechat_login(&started, PHONE, "code-2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(f.poll(&key(11), &started).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unbound_wechat_grants_nothing_and_refusals_keep_the_registration() {
        let mut f = fixture_with(false, false).await;
        let phone = with_apps(&mut f).await;
        let (started, _) = f.start(&key(12), "My phone").await;
        let error = |answer: (StatusCode, serde_json::Value)| {
            (
                answer.0,
                answer.1["error"].as_str().unwrap_or_default().to_owned(),
            )
        };

        // A WeChat of no account: nothing is granted.
        phone.accept_with_unionid("stranger", "oPhoneCarol", "oUnionCarol");
        assert_eq!(
            f.wechat_login(&started, PHONE, "stranger").await,
            (StatusCode::OK, serde_json::json!({ "account": null }))
        );
        // Refusals before WeChat is asked: an app not listed, a malformed request, a flow that
        // does not exist.
        assert_eq!(
            error(f.wechat_login(&started, "wx9999999999999999", "x").await),
            (StatusCode::FORBIDDEN, "not_permitted".to_owned())
        );
        assert_eq!(
            error(f.wechat_login(&started, "gh_123", "x").await),
            (StatusCode::BAD_REQUEST, "bad_request".to_owned())
        );
        let mut gone = started.clone();
        gone.poll.token = "unknown-token".to_owned();
        assert_eq!(
            error(f.wechat_login(&gone, PHONE, "x").await),
            (StatusCode::NOT_FOUND, "not_found".to_owned())
        );
        assert_eq!(phone.asked(), ["stranger"]);
        // WeChat's refusals, and an answer without a unionid.
        assert_eq!(
            error(f.wechat_login(&started, PHONE, "unknown-code").await),
            (StatusCode::BAD_REQUEST, "code_invalid".to_owned())
        );
        phone.accept("bare", "oPhoneAlice");
        assert_eq!(
            error(f.wechat_login(&started, PHONE, "bare").await),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable".to_owned())
        );
        // The account's state, as the consent page checks it.
        let alice = Username::new("alice").unwrap();
        users::set_services(
            &f.state.db,
            &alice,
            gono_server_core::services::Services::NONE,
        )
        .await
        .unwrap();
        phone.accept_with_unionid("no-direct", "oPhoneAlice", "oUnionAlice");
        assert_eq!(
            error(f.wechat_login(&started, PHONE, "no-direct").await),
            (StatusCode::FORBIDDEN, "service_not_enabled".to_owned())
        );
        users::set_services(
            &f.state.db,
            &alice,
            gono_server_core::services::Services::ALL,
        )
        .await
        .unwrap();
        users::set_enabled(&f.state.db, &alice, false)
            .await
            .unwrap();
        phone.accept_with_unionid("disabled", "oPhoneAlice", "oUnionAlice");
        assert_eq!(
            error(f.wechat_login(&started, PHONE, "disabled").await),
            (StatusCode::FORBIDDEN, "account_disabled".to_owned())
        );
        users::set_enabled(&f.state.db, &alice, true).await.unwrap();
        // Through all of it the registration stayed: it is granted now.
        phone.accept_with_unionid("at-last", "oPhoneAlice", "oUnionAlice");
        assert_eq!(
            f.wechat_login(&started, PHONE, "at-last").await.0,
            StatusCode::OK
        );
        assert_eq!(f.poll(&key(12), &started).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn wechats_login_asks_for_two_step_verification_when_the_server_does() {
        let mut f = fixture_with(false, true).await;
        let phone = with_apps(&mut f).await;
        let (started, _) = f.start(&key(13), "My phone").await;
        phone.accept_with_unionid("code", "oPhoneAlice", "oUnionAlice");
        let (status, body) = f.wechat_login(&started, PHONE, "code").await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("two_factor_required"))
        );
        assert_eq!(f.poll(&key(13), &started).await.0, StatusCode::ACCEPTED);

        // Without phone apps there is no WeChat login.
        let f = fixture_with(false, false).await;
        let (started, _) = f.start(&key(14), "My phone").await;
        assert_eq!(started.wechat, None);
        let (status, body) = f.wechat_login(&started, PHONE, "code").await;
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
    }
}
