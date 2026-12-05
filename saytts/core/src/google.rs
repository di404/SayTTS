//! Google 账号登录（OAuth 2.0），给走 Google Cloud 的后端用。
//!
//! 用 Google Cloud 项目（Agent Platform）而不是 AI Studio 的 API key：AI Studio 上 Gemini TTS 每天只能调 100 次。
//! Google Cloud 的接口要 OAuth access token，它一小时就过期，所以存的是 refresh token，用时再换 access token。
//!
//! 登录借用 gcloud：用户运行 `gcloud auth application-default login` 之后，
//! application_default_credentials.json 里已经有 OAuth 客户端和 refresh token。
//! 这样 SayTTS 不需要自己的 OAuth 客户端，源码和发布流程里都不用放 client secret。

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// access token 离过期不到这么久就换新的
const REFRESH_MARGIN: Duration = Duration::from_secs(120);

/// 一个 OAuth 客户端。这里只会是 gcloud 的。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Client {
    pub client_id: String,
    pub client_secret: String,
}

/// 存在本机的登录信息。含 refresh token，不能发给界面。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Login {
    #[serde(flatten)]
    pub client: Client,
    pub refresh_token: String,
}

/// gcloud 的 application_default_credentials.json 在哪。
pub fn gcloud_adc_path() -> Option<PathBuf> {
    let dir = match std::env::var_os("CLOUDSDK_CONFIG") {
        Some(d) => PathBuf::from(d),
        None if cfg!(windows) => PathBuf::from(std::env::var_os("APPDATA")?).join("gcloud"),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config").join("gcloud"),
    };
    let path = dir.join("application_default_credentials.json");
    path.is_file().then_some(path)
}

/// gcloud 登录里的 OAuth 信息，和它记下的配额项目（可能没有）。
pub fn read_gcloud_adc() -> Result<(Login, Option<String>)> {
    let path = gcloud_adc_path().ok_or_else(|| anyhow!("没有找到 gcloud 的登录，请先在终端运行 gcloud auth application-default login"))?;
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path)?).context("gcloud 登录文件格式不对")?;
    ensure!(
        v["type"] == "authorized_user",
        "gcloud 当前用的是服务账号，不是个人账号登录，请运行 gcloud auth application-default login"
    );
    let get = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let login = Login {
        client: Client { client_id: get("client_id"), client_secret: get("client_secret") },
        refresh_token: get("refresh_token"),
    };
    ensure!(!login.refresh_token.is_empty() && !login.client.client_id.is_empty(), "gcloud 登录文件里缺少 refresh token");
    let project = v["quota_project_id"].as_str().map(str::to_string).filter(|s| !s.is_empty());
    Ok((login, project))
}

/// 换来的 access token 和它的过期时间。同一个登录在多次建后端之间共用，免得每次开始、试听都去换。
/// 换了登录就换一个新的缓存（不要清空旧的）：旧登录还在进行的刷新会写回旧缓存，不会混进新登录。
#[derive(Default)]
pub struct TokenCache(Mutex<Option<(String, Instant)>>);

/// 按需提供 access token。
pub struct Tokens {
    login: Login,
    http: reqwest::Client,
    cache: Arc<TokenCache>,
}

impl Tokens {
    pub fn new(login: Login, http: reqwest::Client, cache: Arc<TokenCache>) -> Self {
        Self { login, http, cache }
    }

    /// 一个还有效的 access token。同一时间只有一个请求去换，其余的等它。
    pub async fn token(&self) -> Result<String, AuthError> {
        let mut c = self.cache.0.lock().await;
        if let Some((t, exp)) = c.as_ref()
            && Instant::now() + REFRESH_MARGIN < *exp
        {
            return Ok(t.clone());
        }
        let (t, ttl) = refresh(&self.http, &self.login).await?;
        *c = Some((t.clone(), Instant::now() + ttl));
        Ok(t)
    }

    /// 服务端说 token 无效（401）时调用：下次 `token()` 重新换。
    pub async fn invalidate(&self) {
        *self.cache.0.lock().await = None;
    }

    pub fn redact(&self, s: &str) -> String {
        s.replace(&self.login.refresh_token, "***").replace(&self.login.client.client_secret, "***")
    }
}

/// 换 token 失败。登录本身失效了（被撤销、过期）重试没用，要用户重新登录；网络问题可以重试。
#[derive(Debug)]
pub enum AuthError {
    Expired(anyhow::Error),
    Network(anyhow::Error),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expired(e) | Self::Network(e) => write!(f, "{e:#}"),
        }
    }
}

async fn refresh(http: &reqwest::Client, login: &Login) -> Result<(String, Duration), AuthError> {
    let resp = http
        .post(TOKEN_URL)
        .form(&[
            ("client_id", login.client.client_id.as_str()),
            ("client_secret", login.client.client_secret.as_str()),
            ("refresh_token", login.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .map_err(|e| AuthError::Network(anyhow!("连不上 Google 登录服务：{}", crate::net::describe(&e))))?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let code = v["error"].as_str().unwrap_or_default();
        let desc = v["error_description"].as_str().unwrap_or(code);
        // invalid_grant：refresh token 被撤销或过期；invalid_client：OAuth 客户端被删了
        return Err(if matches!(code, "invalid_grant" | "invalid_client" | "unauthorized_client") {
            AuthError::Expired(anyhow!("Google 登录已失效，请重新登录（{desc}）"))
        } else {
            AuthError::Network(anyhow!("Google 登录服务返回 HTTP {}：{desc}", status.as_u16()))
        });
    }
    let token = v["access_token"].as_str().ok_or_else(|| AuthError::Network(anyhow!("Google 没有返回 access token")))?;
    let ttl = v["expires_in"].as_u64().unwrap_or(3600);
    Ok((token.to_string(), Duration::from_secs(ttl)))
}

/// 先换一次 token，确认登录能用。
pub async fn verify(http: &reqwest::Client, login: &Login) -> Result<()> {
    refresh(http, login).await.map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_round_trips_flat() {
        let l = Login { client: Client { client_id: "i".into(), client_secret: "s".into() }, refresh_token: "r".into() };
        let v = serde_json::to_value(&l).unwrap();
        assert_eq!(v["client_id"], "i");
        assert_eq!(serde_json::from_value::<Login>(v).unwrap(), l);
    }
}
