use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const AUTH_URL: &str = "https://neboai.com/oauth/authorize";
const TOKEN_URL: &str = "https://neboai.com/oauth/token";
// Ends a sign-in (RFC 7009): `neboai auth logout`, and a sign-in that
// replaces one.
const REVOKE_URL: &str = "https://neboai.com/oauth/revoke";
// Dedicated first-party public client for the CLI (PKCE, no secret). Its access
// token is an owner token that the NeboAI API accepts directly. Uses its own
// port 19847 + /auth/neboai/callback redirect so it never collides with the Nebo
// desktop app (which owns port 27895).
const CLIENT_ID: &str = "nbl_neboai_cli";
const REDIRECT_PORT: u16 = 19847;

/// How long the CLI waits on NeboAI to end or refresh a sign-in, and for
/// all the sign-ins still to end at the start of a command together.
const NEBOAI_WAIT: Duration = Duration::from_secs(5);

/// 2026-12-24T00:00:00Z. NeboAI gives every CLI sign-in a sign-in of its own
/// from 2026-12-23 on. A token issued before names the browser sign-in that
/// approved it, which signing out of the CLI cannot end, so it is refreshed
/// once ([`SignIn::token`]): the sign-in the CLI holds from then on is its
/// own, which `neboai auth logout` ends. The token from before still names
/// the browser's sign-in, and NeboAI ends it when that browser signs out; a
/// refresh at the logout would change nothing for it.
const OWN_SIGN_IN_SINCE: i64 = 1_798_070_400;

/// The sign-ins (their folders) this run already asked NeboAI for that one
/// refresh ([`SignIn::refresh_asked_now`]).
static REFRESH_ASKED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[derive(Debug, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
}

impl Credentials {
    pub fn is_expired(&self) -> bool {
        match self.expires_at {
            Some(exp) => chrono::Utc::now().timestamp() >= exp - 60,
            None => false,
        }
    }

    /// NeboAI's answer to a code exchange or a refresh. An answer with no
    /// refresh token keeps `refresh_token`.
    fn from_answer(answer: TokenResponse, refresh_token: Option<String>) -> Self {
        Credentials {
            access_token: answer.access_token,
            refresh_token: answer.refresh_token.or(refresh_token),
            expires_at: answer
                .expires_in
                .map(|exp| chrono::Utc::now().timestamp() + exp),
        }
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

/// What `neboai auth logout` did.
#[derive(Debug, PartialEq)]
enum SignOut {
    NotSignedIn,
    /// Signed out here, and the sign-in ended at NeboAI.
    Ended,
    /// Signed out here; NeboAI could not be reached, and the sign-in is
    /// ended at the next command.
    Pending,
}

/// This computer's sign-in: the folder it is kept in, and where NeboAI
/// refreshes and ends it. [`SignIn::neboai`] is the real one; a test points
/// it at a folder and a stand-in server of its own.
struct SignIn {
    dir: PathBuf,
    token_url: String,
    revoke_url: String,
}

impl SignIn {
    fn neboai() -> Self {
        SignIn {
            dir: dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("neboai"),
            token_url: TOKEN_URL.into(),
            revoke_url: REVOKE_URL.into(),
        }
    }

    fn credentials_path(&self) -> PathBuf {
        self.dir.join("credentials.json")
    }

    /// The access tokens of sign-ins this computer left that NeboAI has not
    /// ended yet.
    fn pending_path(&self) -> PathBuf {
        self.dir.join("pending-sign-outs.json")
    }

    fn load(&self) -> Result<Option<Credentials>> {
        let path = self.credentials_path();
        if !path.exists() {
            return Ok(None);
        }
        let data = std::fs::read_to_string(&path)?;
        let creds: Credentials = serde_json::from_str(&data)?;
        Ok(Some(creds))
    }

    fn save(&self, creds: &Credentials) -> Result<()> {
        write_private(
            &self.credentials_path(),
            &serde_json::to_string_pretty(creds)?,
        )
    }

    fn pending(&self) -> Vec<String> {
        std::fs::read_to_string(self.pending_path())
            .ok()
            .and_then(|data| serde_json::from_str(&data).ok())
            .unwrap_or_default()
    }

    fn keep_pending(&self, tokens: &[String]) -> Result<()> {
        if tokens.is_empty() {
            match std::fs::remove_file(self.pending_path()) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            }
        } else {
            write_private(&self.pending_path(), &serde_json::to_string(tokens)?)
        }
    }

    /// Ends `access_token`'s sign-in at NeboAI. `false`: NeboAI could not
    /// be reached or did not take it, and it is kept to send at the next
    /// command.
    async fn end_sign_in(&self, access_token: &str) -> bool {
        if revoke(&self.revoke_url, access_token).await {
            return true;
        }
        let mut pending = self.pending();
        if !pending.iter().any(|t| t == access_token) {
            pending.push(access_token.to_string());
        }
        if let Err(e) = self.keep_pending(&pending) {
            eprintln!("Could not keep the sign-in for NeboAI to end later: {e}");
        }
        false
    }

    /// Sends the sign-ins still to end, at most [`NEBOAI_WAIT`] in all. What
    /// NeboAI does not take stays for the next command; nothing here fails
    /// a command.
    async fn send_pending(&self) {
        let pending = self.pending();
        if pending.is_empty() {
            return;
        }
        let send = async {
            for token in pending {
                if revoke(&self.revoke_url, &token).await {
                    let left: Vec<String> =
                        self.pending().into_iter().filter(|t| *t != token).collect();
                    self.keep_pending(&left).ok();
                }
            }
        };
        tokio::time::timeout(NEBOAI_WAIT, send).await.ok();
    }

    /// Signs out on this computer at once (`credentials.json` goes), then
    /// ends the sign-in at NeboAI ([`SignIn::end_sign_in`]).
    async fn logout(&self) -> Result<SignOut> {
        let path = self.credentials_path();
        if !path.exists() {
            return Ok(SignOut::NotSignedIn);
        }
        let held = self.load().ok().flatten();
        std::fs::remove_file(&path)?;
        let ended = match held {
            Some(creds) => self.end_sign_in(&creds.access_token).await,
            None => true,
        };
        Ok(if ended {
            SignOut::Ended
        } else {
            SignOut::Pending
        })
    }

    /// The part of `login` after the code exchange: the new sign-in is
    /// saved, and only then is the one it replaced (`old`) ended. `false`:
    /// that end is kept for the next command. It never stops the sign-in.
    async fn signed_in(&self, old: Option<Credentials>, answer: TokenResponse) -> Result<bool> {
        let new = Credentials::from_answer(answer, None);
        self.save(&new)?;
        Ok(match old {
            Some(old) if old.access_token != new.access_token => {
                self.end_sign_in(&old.access_token).await
            }
            _ => true,
        })
    }

    /// The access token to present. One issued before
    /// [`OWN_SIGN_IN_SINCE`] is refreshed once first, so the sign-in this
    /// computer holds is its own and `neboai auth logout` ends it; any
    /// failure presents the token held, as before.
    async fn token(&self) -> Result<String> {
        let creds = self
            .load()?
            .context("Not signed in. Run `neboai auth login` first.")?;

        if creds.is_expired() {
            anyhow::bail!("Session expired. Run `neboai auth login`.");
        }

        if issued_at(&creds.access_token).is_some_and(|iat| iat < OWN_SIGN_IN_SINCE)
            && self.refresh_asked_now()
        {
            if let Some(token) = self.refresh(&creds).await {
                return Ok(token);
            }
        }
        Ok(creds.access_token)
    }

    /// `true` the first time this run asks for this sign-in's one refresh,
    /// `false` from then on.
    fn refresh_asked_now(&self) -> bool {
        let mut asked = REFRESH_ASKED.lock().unwrap_or_else(|p| p.into_inner());
        if asked.contains(&self.dir) {
            return false;
        }
        asked.push(self.dir.clone());
        true
    }

    /// One refresh with the refresh token held, its answer saved. `None`: no
    /// refresh token held, or NeboAI did not refresh.
    async fn refresh(&self, creds: &Credentials) -> Option<String> {
        let refresh_token = creds.refresh_token.as_deref().filter(|t| !t.is_empty())?;
        let resp = neboai_client()
            .post(&self.token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", CLIENT_ID),
            ])
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let answer: TokenResponse = resp.json().await.ok()?;
        let renewed = Credentials::from_answer(answer, creds.refresh_token.clone());
        self.save(&renewed).ok()?;
        Some(renewed.access_token)
    }
}

/// A client that waits on NeboAI no longer than [`NEBOAI_WAIT`].
fn neboai_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(NEBOAI_WAIT)
        .build()
        .unwrap_or_default()
}

/// Asks NeboAI to end the sign-in `access_token` names (RFC 7009). `true`:
/// NeboAI answered 200 (ended, or a token it does not know) or 400 (not
/// this app's token: nothing to end).
async fn revoke(revoke_url: &str, access_token: &str) -> bool {
    let answer = neboai_client()
        .post(revoke_url)
        .form(&[
            ("token", access_token),
            ("token_type_hint", "access_token"),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await;
    matches!(answer, Ok(resp) if resp.status().is_success() || resp.status() == reqwest::StatusCode::BAD_REQUEST)
}

/// When a JWT was issued (`iat`, read, not verified: NeboAI verifies it).
/// `None` for a token that is not a JWT or names no time.
fn issued_at(token: &str) -> Option<i64> {
    use base64::Engine;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1)?)
        .ok()?;
    serde_json::from_slice::<serde_json::Value>(&claims)
        .ok()?
        .get("iat")?
        .as_i64()
}

/// Writes `data` at `path`, readable by this user only: it is an account
/// credential.
fn write_private(path: &Path, data: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn load_credentials() -> Result<Option<Credentials>> {
    SignIn::neboai().load()
}

pub async fn login() -> Result<()> {
    let here = SignIn::neboai();
    // The sign-in this one replaces: ended once the new one is saved.
    let old = here.load().ok().flatten();

    // PKCE verifier/challenge plus a state value tying the callback to this run.
    let verifier = random_urlsafe(32);
    let challenge = generate_pkce_challenge(&verifier);
    let state = random_urlsafe(16);

    let redirect_uri = format!("http://localhost:{REDIRECT_PORT}/auth/neboai/callback");
    let auth_url = format!(
        "{AUTH_URL}?client_id={CLIENT_ID}&redirect_uri={}&response_type=code&scope={}&state={state}&code_challenge={challenge}&code_challenge_method=S256",
        urlencoding::encode(&redirect_uri),
        urlencoding::encode("openid profile email")
    );

    // Bind before opening the browser so the redirect always has a listener.
    let server = tiny_http::Server::http(format!("127.0.0.1:{REDIRECT_PORT}")).map_err(|e| {
        anyhow::anyhow!("Could not listen on port {REDIRECT_PORT} for the sign-in callback: {e}")
    })?;

    println!("Opening your browser to sign in to NeboAI...");
    println!("If it doesn't open, visit:\n{auth_url}\n");
    open::that(&auth_url).ok();
    println!("In your browser, click Sign in to finish.");
    println!("Waiting for sign-in...");

    let code = loop {
        let request = server
            .recv_timeout(std::time::Duration::from_secs(600))
            .context("Failed to receive the sign-in callback")?
            .context("Timed out waiting for sign-in. Run `neboai auth login` again.")?;
        let url = url::Url::parse(&format!("http://localhost{}", request.url()))?;
        if url.path() != "/auth/neboai/callback" {
            // Browsers also ask for /favicon.ico and the like.
            request.respond(tiny_http::Response::empty(404)).ok();
            continue;
        }
        let param = |name: &str| {
            url.query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.to_string())
        };
        let (page, result) = if let Some(err) = param("error") {
            (
                "Sign-in was cancelled. You can close this tab.",
                Err(anyhow::anyhow!("Sign-in failed: {err}")),
            )
        } else if param("state").as_deref() != Some(state.as_str()) {
            (
                "Sign-in could not be verified. You can close this tab.",
                Err(anyhow::anyhow!(
                    "Sign-in failed: the callback did not match this request"
                )),
            )
        } else if let Some(code) = param("code") {
            ("Signed in to NeboAI. You can close this tab.", Ok(code))
        } else {
            (
                "Sign-in failed. You can close this tab.",
                Err(anyhow::anyhow!(
                    "Sign-in failed: no authorization code received"
                )),
            )
        };
        let response =
            tiny_http::Response::from_string(format!("<html><body><h1>{page}</h1></body></html>"))
                .with_header(
                    "Content-Type: text/html"
                        .parse::<tiny_http::Header>()
                        .unwrap(),
                );
        request.respond(response).ok();
        break result?;
    };

    // Exchange code for token
    let client = reqwest::Client::new();
    let resp = client
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", &code),
            ("redirect_uri", &redirect_uri),
            ("code_verifier", &verifier),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        let body = resp.text().await?;
        anyhow::bail!("Token exchange failed: {body}");
    }

    let token: TokenResponse = resp.json().await?;
    let old_ended = here.signed_in(old, token).await?;
    // Listing accounts also sets up the free publisher account on first use.
    match crate::api::resolve_account(None).await {
        Ok(account) => println!("Signed in. Publishing as @{}.", account.slug),
        Err(_) => println!("Signed in."),
    }
    if !old_ended {
        println!("NeboAI could not be reached to end your previous sign-in. It will be ended the next time you run neboai.");
    }
    Ok(())
}

pub async fn status() -> Result<()> {
    match load_credentials()? {
        None => println!("Not signed in. Run `neboai auth login`."),
        Some(creds) if creds.is_expired() => {
            println!("Session expired. Run `neboai auth login`.")
        }
        // Ask the server, so a revoked or deleted session isn't reported as signed in.
        Some(_) => match crate::api::resolve_account(None).await {
            Ok(account) => println!("Signed in to NeboAI. Publishing as @{}.", account.slug),
            Err(e) => println!("Signed in locally, but NeboAI did not accept the session ({e}). Run `neboai auth login`."),
        },
    }
    Ok(())
}

pub async fn logout() -> Result<()> {
    match SignIn::neboai().logout().await? {
        SignOut::NotSignedIn => println!("Not signed in."),
        SignOut::Ended => println!("Signed out."),
        SignOut::Pending => {
            println!("Signed out.");
            println!("NeboAI could not be reached. Your sign-in there will be ended the next time you run neboai.");
        }
    }
    Ok(())
}

pub async fn get_token() -> Result<String> {
    SignIn::neboai().token().await
}

/// The sign-ins this computer left that NeboAI has not ended yet, sent
/// again: at the start of every command, at most 5 seconds, never failing
/// it.
pub async fn send_pending_sign_outs() {
    SignIn::neboai().send_pending().await
}

fn random_urlsafe(len: usize) -> String {
    use base64::Engine;
    let mut bytes = vec![0u8; len];
    getrandom::getrandom(&mut bytes).expect("OS random number generator unavailable");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn generate_pkce_challenge(verifier: &str) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash)
}

mod urlencoding {
    pub fn encode(s: &str) -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type Asked = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

    /// A stand-in NeboAI: `/oauth/revoke` answers `revoke` in turn (the
    /// last one from then on), `/oauth/token` answers `token`, and every
    /// request's path and form is kept.
    fn neboai(revoke: Vec<u16>, token: (u16, String)) -> (String, Asked) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let asked: Asked = Arc::default();
        let seen = asked.clone();
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let path = request.url().to_string();
                let form = url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect();
                let (status, text) = {
                    let mut seen = seen.lock().unwrap();
                    let revokes = seen.iter().filter(|(p, _)| p == "/oauth/revoke").count();
                    seen.push((path.clone(), form));
                    match path.as_str() {
                        "/oauth/revoke" => {
                            let status = revoke.get(revokes).or(revoke.last()).copied();
                            (status.unwrap_or(200), String::new())
                        }
                        "/oauth/token" => token.clone(),
                        _ => (404, String::new()),
                    }
                };
                request
                    .respond(tiny_http::Response::from_string(text).with_status_code(status))
                    .ok();
            }
        });
        (url, asked)
    }

    /// This computer's sign-in kept in a folder of the test's own, with
    /// NeboAI at `url`.
    fn sign_in_at(name: &str, url: &str) -> SignIn {
        let dir = std::env::temp_dir().join(format!("neboai-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        SignIn {
            dir,
            token_url: format!("{url}/oauth/token"),
            revoke_url: format!("{url}/oauth/revoke"),
        }
    }

    fn held(access_token: &str) -> Credentials {
        Credentials {
            access_token: access_token.into(),
            refresh_token: Some("r1".into()),
            expires_at: None,
        }
    }

    /// An unsigned JWT with `claims`: only its claims are read here.
    fn jwt(claims: serde_json::Value) -> String {
        use base64::Engine;
        let b = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!("{}.{}.sig", b(r#"{"alg":"HS256"}"#), b(&claims.to_string()))
    }

    fn revokes(asked: &Asked) -> Vec<HashMap<String, String>> {
        let asked = asked.lock().unwrap();
        asked
            .iter()
            .filter(|(path, _)| path == "/oauth/revoke")
            .map(|(_, form)| form.clone())
            .collect()
    }

    #[tokio::test]
    async fn logout_ends_the_sign_in_then_forgets_it() {
        let (url, asked) = neboai(vec![200], (404, String::new()));
        let here = sign_in_at("logout-ends", &url);
        here.save(&held("tok-1")).unwrap();

        assert_eq!(here.logout().await.unwrap(), SignOut::Ended);

        assert!(!here.credentials_path().exists(), "signed out here");
        let revokes = revokes(&asked);
        assert_eq!(revokes.len(), 1, "one end posted");
        assert_eq!(revokes[0]["token"], "tok-1");
        assert_eq!(revokes[0]["token_type_hint"], "access_token");
        assert_eq!(revokes[0]["client_id"], CLIENT_ID);
        assert!(here.pending().is_empty());
        let _ = std::fs::remove_dir_all(&here.dir);
    }

    #[tokio::test]
    async fn logout_signs_out_here_when_neboai_cannot_be_reached() {
        let (url, _) = neboai(vec![503], (404, String::new()));
        let here = sign_in_at("logout-unreachable", &url);
        here.save(&held("tok-1")).unwrap();

        assert_eq!(here.logout().await.unwrap(), SignOut::Pending);

        assert!(!here.credentials_path().exists(), "signed out here");
        assert_eq!(here.pending(), ["tok-1"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(here.pending_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "kept like credentials.json");
        }
        let _ = std::fs::remove_dir_all(&here.dir);
    }

    #[tokio::test]
    async fn logout_takes_a_400_as_done() {
        let (url, asked) = neboai(vec![400], (404, String::new()));
        let here = sign_in_at("logout-400", &url);
        here.save(&held("tok-1")).unwrap();

        assert_eq!(here.logout().await.unwrap(), SignOut::Ended);

        assert_eq!(revokes(&asked).len(), 1);
        assert!(here.pending().is_empty());
        let _ = std::fs::remove_dir_all(&here.dir);
    }

    #[tokio::test]
    async fn login_signs_in_first_then_ends_the_old_sign_in() {
        let (url, asked) = neboai(vec![500], (404, String::new()));
        let here = sign_in_at("login-replaces", &url);
        here.save(&held("old-tok")).unwrap();
        let old = here.load().unwrap();
        let answer = TokenResponse {
            access_token: "new-tok".into(),
            refresh_token: Some("r2".into()),
            expires_in: None,
        };

        assert!(
            !here.signed_in(old, answer).await.unwrap(),
            "the old end is pending"
        );

        let now = here.load().unwrap().unwrap();
        assert_eq!(
            (now.access_token.as_str(), now.refresh_token.as_deref()),
            ("new-tok", Some("r2"))
        );
        assert_eq!(revokes(&asked)[0]["token"], "old-tok");
        assert_eq!(here.pending(), ["old-tok"]);
        let _ = std::fs::remove_dir_all(&here.dir);
    }

    #[tokio::test]
    async fn a_pending_end_is_sent_at_the_next_command() {
        let (url, asked) = neboai(vec![200, 503, 200], (404, String::new()));
        let here = sign_in_at("pending-sent", &url);
        here.keep_pending(&["tok-a".into(), "tok-b".into()])
            .unwrap();

        here.send_pending().await;
        assert_eq!(here.pending(), ["tok-b"], "what NeboAI did not take stays");

        here.send_pending().await;
        assert!(here.pending().is_empty());
        assert!(!here.pending_path().exists());
        let tokens: Vec<String> = revokes(&asked)
            .into_iter()
            .map(|f| f["token"].clone())
            .collect();
        assert_eq!(tokens, ["tok-a", "tok-b", "tok-b"]);
        let _ = std::fs::remove_dir_all(&here.dir);
    }

    #[tokio::test]
    async fn a_token_from_before_the_change_is_refreshed_once() {
        let old = jwt(serde_json::json!({"ownerId": "o1", "iat": 1_798_000_000}));
        let new = jwt(serde_json::json!({"ownerId": "o1", "iat": 1_798_100_000}));
        let answer = serde_json::json!({"access_token": new, "refresh_token": "r2", "expires_in": 315_360_000});
        let (url, asked) = neboai(vec![200], (200, answer.to_string()));
        let here = sign_in_at("refresh-once", &url);
        here.save(&held(&old)).unwrap();

        assert_eq!(here.token().await.unwrap(), new);
        assert_eq!(here.token().await.unwrap(), new);

        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "one refresh");
        assert_eq!(asked[0].0, "/oauth/token");
        assert_eq!(asked[0].1["grant_type"], "refresh_token");
        assert_eq!(asked[0].1["refresh_token"], "r1");
        assert_eq!(asked[0].1["client_id"], CLIENT_ID);
        let saved = here.load().unwrap().unwrap();
        assert_eq!(
            (saved.access_token, saved.refresh_token.as_deref()),
            (new, Some("r2"))
        );
        let _ = std::fs::remove_dir_all(&here.dir);
    }

    #[tokio::test]
    async fn each_sign_in_is_refreshed_once_whatever_else_ran() {
        let old = jwt(serde_json::json!({"ownerId": "o1", "iat": 1_798_000_000}));
        let new = jwt(serde_json::json!({"ownerId": "o1", "iat": 1_798_100_000}));
        let answer = serde_json::json!({"access_token": new, "refresh_token": "r2"});
        for name in ["refresh-first", "refresh-second"] {
            let (url, asked) = neboai(vec![200], (200, answer.to_string()));
            let here = sign_in_at(name, &url);
            here.save(&held(&old)).unwrap();

            assert_eq!(here.token().await.unwrap(), new, "{name}: refreshed");
            assert_eq!(asked.lock().unwrap().len(), 1, "{name}: one refresh");
            let _ = std::fs::remove_dir_all(&here.dir);
        }
    }

    #[tokio::test]
    async fn a_token_from_after_the_change_is_not_refreshed() {
        let own = jwt(serde_json::json!({"ownerId": "o1", "iat": 1_798_070_400}));
        let (url, asked) = neboai(vec![200], (500, String::new()));
        let here = sign_in_at("refresh-not", &url);
        here.save(&held(&own)).unwrap();

        assert_eq!(here.token().await.unwrap(), own);
        assert!(asked.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&here.dir);
    }
}
