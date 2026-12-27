//! Personal Trakt Development app sign-in and on-demand history sync.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use twologit_core::UtcMillis;
use twologit_core::query::{SpotifySignInState, TraktSignIn, TraktSignInStatus, TraktStatus};
use twologit_core::secret::SecretString;
use twologit_ipc::{ErrorCode, Response};
use twologit_storage::trakt as store;

use crate::music::spotify::{self, CallbackOutcome, Pkce};

use super::net::{self, BaseUrl, NetError, Request};
use super::{Ctx, db, secret, storage_error, trakt, unavailable};

const AUTH_URL: &str = "https://auth.trakt.tv";
const CALLBACK_PORT: u16 = 47822;
const CALLBACK_PATH: &str = "/2logit/trakt/callback";
const REDIRECT_URI: &str = "http://127.0.0.1:47822/2logit/trakt/callback";
const SIGN_IN_LIMIT: Duration = Duration::from_secs(300);
const MAX_PAGES: u32 = 50;

#[derive(Default)]
pub(super) struct Control {
    operation: Arc<tokio::sync::Mutex<()>>,
    refresh: tokio::sync::Mutex<()>,
    stopping: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    sign_in: Option<(i64, TraktSignInStatus)>,
    sequence: i64,
    syncing: bool,
    last_attempt: Option<Instant>,
    last_error: Option<String>,
    imported: u64,
    skipped: u64,
    history_limited: bool,
}

impl Control {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn finish_refresh(&self) {
        self.stopping.store(true, Ordering::Release);
        let _ = tokio::time::timeout(Duration::from_secs(20), self.refresh.lock()).await;
    }
}

#[derive(Serialize)]
#[serde(tag = "grant_type", rename_all = "snake_case")]
enum Grant<'a> {
    AuthorizationCode {
        client_id: &'a str,
        code: &'a SecretString,
        code_verifier: &'a SecretString,
        redirect_uri: &'static str,
    },
    RefreshToken {
        client_id: &'a str,
        refresh_token: &'a SecretString,
    },
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: SecretString,
    refresh_token: SecretString,
    expires_in: i64,
}

#[derive(Serialize, Deserialize)]
struct Tokens {
    access: SecretString,
    refresh: SecretString,
    expires_at: UtcMillis,
}

fn auth_url(client_id: &str, state: &str, pkce: &Pkce) -> String {
    format!(
        "{AUTH_URL}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&state={state}&code_challenge={}&code_challenge_method=S256",
        net::encode_query(client_id),
        net::encode_query(REDIRECT_URI),
        pkce.challenge,
    )
}

async fn token(grant: Grant<'_>, now: UtcMillis) -> Result<Tokens, NetError> {
    let base = BaseUrl::parse(AUTH_URL)?;
    let client_id = match &grant {
        Grant::AuthorizationCode { client_id, .. } | Grant::RefreshToken { client_id, .. } => {
            *client_id
        }
    };
    let body = serde_json::to_vec(&grant)
        .map_err(|_| NetError::Protocol("could not encode Trakt sign-in request".into()))?;
    let request = Request::post_json(&base, "/oauth/token", body)
        .header("User-Agent", concat!("2LogIt/", env!("CARGO_PKG_VERSION")))
        .header("trakt-api-version", "2")
        .header("trakt-api-key", client_id)
        .deadline(Duration::from_secs(15))
        .cap(32 * 1024);
    let response: TokenResponse = net::send(request).await?.json()?;
    let expires_at = response
        .expires_in
        .checked_mul(1000)
        .and_then(|lifetime| now.checked_add(lifetime))
        .filter(|&expires_at| expires_at > now)
        .ok_or_else(|| NetError::Protocol("invalid Trakt token expiry".into()))?;
    if response.access_token.is_empty() || response.refresh_token.is_empty() {
        return Err(NetError::Protocol(
            "Trakt returned incomplete tokens".into(),
        ));
    }
    Ok(Tokens {
        access: response.access_token,
        refresh: response.refresh_token,
        expires_at,
    })
}

fn protected_tokens(tokens: &Tokens) -> Result<Vec<u8>, Response> {
    let json = serde_json::to_string(tokens)
        .map_err(|_| unavailable("Could not prepare the Trakt credentials."))?;
    secret::protect(&SecretString::new(json))
        .map_err(|_| unavailable("Windows could not protect the Trakt credentials."))
}

async fn save_tokens(ctx: &Ctx, client_id: String, tokens: &Tokens) -> Result<(), Response> {
    let protected = protected_tokens(tokens)?;
    db(&ctx.writer, move |c| {
        store::save_account(c, &client_id, &protected)
    })
    .await
    .map_err(storage_error)
}

pub(super) async fn status(ctx: &Ctx) -> Result<Response, Response> {
    let account = db(&ctx.writer, |c| store::account(c))
        .await
        .map_err(storage_error)?;
    let state = ctx.trakt.state();
    Ok(Response::TraktStatus(TraktStatus {
        signed_in: account.is_some(),
        syncing: state.syncing,
        last_sync_utc_ms: account.and_then(|account| account.last_sync_utc_ms),
        last_error: state.last_error.clone(),
        imported: state.imported,
        skipped: state.skipped,
        history_limited: state.history_limited,
    }))
}

pub(super) async fn start(ctx: &Arc<Ctx>, client_id: String) -> Result<Response, Response> {
    let client_id = client_id.trim().to_owned();
    if !trakt::valid_client_id(&client_id) {
        return Err(Response::error(
            ErrorCode::BadRequest,
            "Enter the Trakt Client ID as a single line without spaces (up to 256 characters).",
        ));
    }
    let operation = Arc::clone(&ctx.trakt.operation)
        .try_lock_owned()
        .map_err(|_| Response::error(ErrorCode::Conflict, "A Trakt operation is in progress."))?;
    if db(&ctx.writer, |c| store::account(c))
        .await
        .map_err(storage_error)?
        .is_some()
    {
        return Err(Response::error(
            ErrorCode::Conflict,
            "Disconnect the current Trakt account first.",
        ));
    }
    let pkce = spotify::new_pkce().map_err(|_| unavailable("Could not start Trakt sign-in."))?;
    let oauth_state =
        spotify::new_state().map_err(|_| unavailable("Could not start Trakt sign-in."))?;
    let (listener, port) = spotify::bind_callback(CALLBACK_PORT)
        .map_err(|_| unavailable("Cannot open Trakt's local sign-in port 47822."))?;
    let sign_in_id = {
        let mut state = ctx.trakt.state();
        state.sequence += 1;
        let id = state.sequence;
        state.sign_in = Some((id, sign_in_status(SpotifySignInState::Waiting, None)));
        id
    };
    let url = auth_url(&client_id, &oauth_state, &pkce);
    let expires_utc_ms = ctx.now().saturating_add(SIGN_IN_LIMIT.as_millis() as i64);
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let _operation = operation;
        let outcome =
            spotify::serve_callback_path(listener, port, oauth_state, SIGN_IN_LIMIT, CALLBACK_PATH)
                .await;
        let status = match outcome {
            None => sign_in_status(SpotifySignInState::Expired, None),
            Some(CallbackOutcome::Denied(_)) => sign_in_status(SpotifySignInState::Denied, None),
            Some(CallbackOutcome::Code(code)) => {
                let grant = Grant::AuthorizationCode {
                    client_id: &client_id,
                    code: &code,
                    code_verifier: &pkce.verifier,
                    redirect_uri: REDIRECT_URI,
                };
                match token(grant, ctx.now()).await {
                    Ok(tokens) => match save_tokens(&ctx, client_id, &tokens).await {
                        Ok(()) => sign_in_status(SpotifySignInState::Granted, None),
                        Err(_) => sign_in_status(
                            SpotifySignInState::Failed,
                            Some("Could not save the Trakt sign-in.".into()),
                        ),
                    },
                    Err(error) => {
                        sign_in_status(SpotifySignInState::Failed, Some(error.to_string()))
                    }
                }
            }
        };
        ctx.trakt.state().sign_in = Some((sign_in_id, status));
    });
    Ok(Response::TraktSignIn(TraktSignIn {
        sign_in_id,
        auth_url: url,
        expires_utc_ms,
    }))
}

fn sign_in_status(state: SpotifySignInState, message: Option<String>) -> TraktSignInStatus {
    TraktSignInStatus { state, message }
}

pub(super) fn poll(ctx: &Ctx, sign_in_id: i64) -> Response {
    let status = ctx
        .trakt
        .state()
        .sign_in
        .as_ref()
        .filter(|(id, _)| *id == sign_in_id)
        .map(|(_, status)| status.clone())
        .unwrap_or_else(|| sign_in_status(SpotifySignInState::Expired, None));
    Response::TraktSignInStatus(status)
}

pub(super) async fn disconnect(ctx: &Ctx) -> Result<Response, Response> {
    let _operation = ctx.trakt.operation.try_lock().map_err(|_| {
        Response::error(
            ErrorCode::Conflict,
            "Wait for the current Trakt operation to finish.",
        )
    })?;
    db(&ctx.writer, |c| store::clear_account(c))
        .await
        .map_err(storage_error)?;
    let mut state = ctx.trakt.state();
    let sequence = state.sequence;
    *state = State {
        sequence,
        ..State::default()
    };
    Ok(Response::TraktStatus(TraktStatus::default()))
}

pub(super) async fn sync(ctx: &Arc<Ctx>) -> Result<Response, Response> {
    let Ok(operation) = Arc::clone(&ctx.trakt.operation).try_lock_owned() else {
        return status(ctx).await;
    };
    let account = db(&ctx.writer, |c| store::account(c))
        .await
        .map_err(storage_error)?
        .ok_or_else(|| Response::error(ErrorCode::Conflict, "Sign in to Trakt first."))?;
    let throttled = {
        let mut state = ctx.trakt.state();
        let throttled = state
            .last_attempt
            .is_some_and(|at| at.elapsed() < Duration::from_secs(15));
        if !throttled {
            state.last_attempt = Some(Instant::now());
            state.syncing = true;
            state.last_error = None;
        }
        throttled
    };
    if !throttled {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _operation = operation;
            let result = sync_history(&ctx, account).await;
            let mut state = ctx.trakt.state();
            state.syncing = false;
            match result {
                Ok((imported, skipped, history_limited)) => {
                    state.imported = imported;
                    state.skipped = skipped;
                    state.history_limited = history_limited;
                }
                Err(message) => state.last_error = Some(message),
            }
        });
    }
    status(ctx).await
}

async fn sync_history(ctx: &Ctx, account: store::Account) -> Result<(u64, u64, bool), String> {
    let secret = secret::unprotect(&account.protected)?;
    let mut tokens: Tokens = serde_json::from_str(secret.expose()).map_err(|_| {
        "Could not read the stored Trakt credentials. Connect the account again.".to_owned()
    })?;
    let now = ctx.now();
    if tokens.expires_at <= now.saturating_add(60_000) {
        tokens = refresh(ctx, &account.client_id, &tokens).await?;
    }
    let mut imported = 0;
    let mut skipped = 0;
    let mut refreshed = false;
    let mut page = 1;
    let history_limited = loop {
        let result =
            match trakt::watch_history(&account.client_id, &tokens.access, page, now, ctx.tz_at)
                .await
            {
                Err(NetError::Status(401)) if !refreshed => {
                    tokens = refresh(ctx, &account.client_id, &tokens).await?;
                    refreshed = true;
                    continue;
                }
                result => result.map_err(|e| e.to_string())?,
            };
        imported += db(&ctx.writer, move |c| {
            store::apply_history(c, &result.items, now)
        })
        .await
        .map_err(|_| "Could not save Trakt watch history.".to_owned())?;
        skipped += result.invalid as u64;
        match result.next_page {
            Some(next) if next <= MAX_PAGES => page = next,
            next => break next.is_some(),
        }
    };
    let finished = ctx.now();
    db(&ctx.writer, move |c| store::finish_sync(c, finished))
        .await
        .map_err(|_| "Could not save the Trakt sync status.".to_owned())?;
    Ok((imported, skipped, history_limited))
}

async fn refresh(ctx: &Ctx, client_id: &str, tokens: &Tokens) -> Result<Tokens, String> {
    // Trakt invalidates the previous refresh token as soon as it returns a
    // replacement. Keep the server runtime alive until that token is stored.
    let _refresh = ctx.trakt.refresh.lock().await;
    if ctx.trakt.stopping.load(Ordering::Acquire) {
        return Err("2LogIt is stopping.".into());
    }
    let grant = Grant::RefreshToken {
        client_id,
        refresh_token: &tokens.refresh,
    };
    let fresh = token(grant, ctx.now()).await.map_err(|e| match e {
        NetError::Status(400 | 401 | 403) => {
            "Trakt refused the saved sign-in. Disconnect and connect it again.".into()
        }
        error => error.to_string(),
    })?;
    save_tokens(ctx, client_id.to_owned(), &fresh)
        .await
        .map_err(|_| "Could not save the refreshed Trakt sign-in.".to_owned())?;
    Ok(fresh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn trakt_callback_ignores_spotify_path_and_accepts_its_own_path() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let (listener, port) = spotify::bind_callback(0).unwrap();
        let task = tokio::spawn(spotify::serve_callback_path(
            listener,
            port,
            "test-state".into(),
            Duration::from_secs(5),
            CALLBACK_PATH,
        ));
        for (path, status) in [(spotify::CALLBACK_PATH, "404"), (CALLBACK_PATH, "200")] {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let request = format!(
                "GET {path}?state=test-state&code=test-code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
        }
        assert!(
            matches!(task.await.unwrap(), Some(CallbackOutcome::Code(code)) if code.expose() == "test-code")
        );
    }

    #[test]
    fn token_exchange_uses_pkce_without_a_client_secret() {
        let pkce = spotify::new_pkce().unwrap();
        let client_id = "fixture-A_Z+/=&";
        assert!(trakt::valid_client_id(client_id));
        assert!(!trakt::valid_client_id("fixture\r\nInjected: header"));
        let url = auth_url(client_id, "fixture-state", &pkce);
        assert!(url.starts_with("https://auth.trakt.tv/oauth/authorize?"));
        assert!(url.contains("&client_id=fixture-A_Z%2B%2F%3D%26&"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&net::encode_query(REDIRECT_URI)));
        let code = SecretString::new("fixture-code".into());
        let body = serde_json::to_value(Grant::AuthorizationCode {
            client_id,
            code: &code,
            code_verifier: &pkce.verifier,
            redirect_uri: REDIRECT_URI,
        })
        .unwrap();
        assert_eq!(body["grant_type"], "authorization_code");
        assert_eq!(body["client_id"], client_id);
        assert_eq!(body["code_verifier"], pkce.verifier.expose());
        assert!(body.get("client_secret").is_none());
    }
}
