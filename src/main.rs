use axum::{
    Router,
    extract::{Path, State},
    response::{IntoResponse, Response},
    routing::get,
};
use axum_extra::{TypedHeader, headers};
use bytes::Bytes;
use http::HeaderMap;
use lru::LruCache;
use regex::Regex;
use reqwest::{Client, StatusCode, header};
use std::{
    borrow::Cow,
    net::{Ipv4Addr, SocketAddrV4},
    num::NonZeroUsize,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;
use tower_http::cors::CorsLayer;

const LISTEN_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3000);
const UPSTREAM_PREFIX: &str = "https://ssl.pstatic.net/static/nng/glive/resource/p/static/js/";
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_CAP: NonZeroUsize = NonZeroUsize::new(32).unwrap();

const RUNTIME_SCRIPT: &str = include_str!("runtime.js");

static SHARED_MODULE_IMPORTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?-u)(\bfrom\s*|\bimport\s*(?:\(\s*)?)(["'`])\./((?:rolldown-runtime|common-vendor|date-vendor)-[[:alnum:]_-]+\.js)(["'`])"#,
    )
    .expect("shared module import regex should compile")
});

struct CachedResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

type Cached = Arc<CachedResponse>;

impl IntoResponse for &CachedResponse {
    fn into_response(self) -> Response {
        (self.status, self.headers.clone(), self.body.clone()).into_response()
    }
}

#[derive(Clone)]
struct AppState {
    client: Client,
    cache: Arc<Mutex<LruCache<String, Cached>>>,
}

struct Patch {
    name: &'static str,
    pattern: Regex,
    replacement: &'static str,
}

static PLAYER_PATCHES: LazyLock<[Patch; 10]> = LazyLock::new(|| {
    [
        ("p2p", r#"(?-u)`p2pPath`"#, "`p2p`"),
        (
            "low_res",
            r#"(?-u)forceLowResolution:!!\w+\.dab"#,
            "forceLowResolution:!1",
        ),
        (
            "popup",
            r#"(?-u)&&([\w$]+\.createElement\([\w$]+,\{confirmHandler:\w+=>\{\w+\.isTrusted)"#,
            "&&!1&&$1",
        ),
        (
            "mid_ad",
            r#"(?-u)([[:alnum:]_$]+\.createElement\([[:alnum:]_$]+,\{player:[[:alnum:]_$]+,channelId:[[:alnum:]_$]+\.channelId,liveId:[[:alnum:]_$]+\.liveId,midAdsInfo:[[:alnum:]_$]+,showMidAd:)"#,
            "!1&&$1",
        ),
        (
            "chat_blind_show",
            r#"(?-u)(case [[:alnum:]_$]+\.NORMAL:([[:alnum:]_$]+)=([[:alnum:]_$]+)\.content,([[:alnum:]_$]+)=!1;break;case [[:alnum:]_$]+\.CBOTBLIND:[[:print:]]{0,200}?;break;)default:[[:alnum:]_$]+=\$t\(`live_chatting_message\.message_blinded`\),[[:alnum:]_$]+=!0;break"#,
            "${1}default:$2=$3.content,$4=!1;break",
        ),
        (
            "chat_blind_color",
            r#"(?-u)style:\{color:([[:alnum:]_$]+)\.profile\?\.title\?\.color\}"#,
            "style:{color:$1.status===`BLIND`?`#ff4d4f`:$1.profile?.title?.color}",
        ),
        (
            "chat_timestamp",
            r#"(?-u)(([[:alnum:]_$]+)\.createElement\(`div`,\{className:[[:alnum:]_$]+\.chatting_message\},)([[:alnum:]_$]+\.createElement\(`button`,\{type:`button`,className:[[:alnum:]_$]+\.nickname,[[:print:]]{0,240}?profileCard:([[:alnum:]_$]+)\.profile,)"#,
            "${1}$2.createElement(`span`,{style:{color:`var(--color-content-04)`,marginRight:`4px`}},new Date($4.time).toTimeString().slice(0,5)),${3}",
        ),
        (
            "expose_core",
            r#"(?-u)let ([[:alnum:]_$]+)=([[:alnum:]_$]+)\._corePlayer\?\?([[:alnum:]_$]+),"#,
            "let $1=window.__chzzkCore=$2._corePlayer??$3,",
        ),
        (
            "no_tunnel",
            r#"(?-u)=[[:alnum:]_$]+\(\)([;,][[:alnum:]_$]+\?\.addEventListener\(`error`,\(\{originUrl:)"#,
            "=void 0$1",
        ),
        (
            "pre_ad",
            r#"(?-u)(let ([[:alnum:]_$]+)=[[:alnum:]_$]+=>\{[[:print:]]{0,80}?complete: \$\{[[:alnum:]_$]+\}`[[:print:]]{0,500}?;)(try\{[[:alnum:]_$]+\.info\(`\$\{[[:alnum:]_$]+\} Ads Apply tunneling\? )"#,
            "${1}${2}(`NO_ADS`);return;${3}",
        ),
    ]
    .map(|(name, pattern, replacement)| Patch {
        name,
        pattern: Regex::new(pattern).expect("player patch regex should compile"),
        replacement,
    })
});

// player-vendor stays proxy-relative (see SHARED_MODULE_IMPORTS), so the live player
// bundle graph loads one patched copy from the proxy.
static PLAYER_VENDOR_PATCHES: LazyLock<[Patch; 2]> = LazyLock::new(|| {
    [
        Patch {
            name: "live_pause_resume",
            // MediaProvider._attachPlayer pause handler: only move forward to the live
            // edge, never rewind to seekable.end after the warm-up pause.
            pattern: Regex::new(
                r#"(?-u)(\.seekable;if\([[:alnum:]_$]+\?\.length>0\)\{var [[:alnum:]_$]+=[[:alnum:]_$]+\.end\([[:alnum:]_$]+\.length-1\);isFinite\()([[:alnum:]_$]+)(\)&&)(\()([[:alnum:]_$]+)(\.currentTime=)([[:alnum:]_$]+)(\))"#,
            )
            .expect("player vendor patch regex should compile"),
            replacement: "${1}${2}${3}${2}>${5}.currentTime&&(${5}${6}${7}${8}",
        },
        Patch {
            name: "expose_vue",
            // hardenVueInstanceRef deletes $el.__vue__, so runtime.js needs the player's
            // Vue constructor (with its registered pzp components) exposed directly.
            pattern: Regex::new(
                r#"(?-u)([[:alnum:]_$]+)(\.default\.use\([[:alnum:]_$]+\.hardenVueInstanceRef\))"#,
            )
            .expect("player vendor patch regex should compile"),
            replacement: "window.__chzzkVue=${1}.default,${1}${2}",
        },
    ]
});

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                let directives = if cfg!(debug_assertions) {
                    concat!("info,", env!("CARGO_CRATE_NAME"), "=debug")
                } else {
                    "info"
                };
                tracing_subscriber::EnvFilter::new(directives)
            }),
        )
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::new(
            "%Y-%m-%d %H:%M:%S".to_owned(),
        ))
        .init();

    let client = Client::builder().timeout(UPSTREAM_TIMEOUT).build()?;
    let state = AppState {
        client,
        cache: Arc::new(Mutex::new(LruCache::new(CACHE_CAP))),
    };

    let app = Router::new()
        .route("/{player_link}", get(chzzk))
        .layer(CorsLayer::permissive())
        .with_state(state);

    let listener = TcpListener::bind(LISTEN_ADDR).await?;
    tracing::info!("listening on {}", listener.local_addr()?);

    axum::serve(listener, app).await?;
    Ok(())
}

async fn chzzk(
    State(state): State<AppState>,
    Path(player_link): Path<String>,
    user_agent: Option<TypedHeader<headers::UserAgent>>,
    cache_control: Option<TypedHeader<headers::CacheControl>>,
) -> Result<Response, AppError> {
    let bypass_cache = cache_control.is_some_and(|TypedHeader(directives)| directives.no_cache());
    tracing::debug!(%player_link, has_user_agent = user_agent.is_some(), bypass_cache, "handling request");

    if !player_link.ends_with(".js") {
        tracing::warn!(%player_link, "rejecting invalid player link");
        return Ok((StatusCode::BAD_REQUEST, "invalid player link").into_response());
    }

    let cached = if bypass_cache {
        None
    } else {
        let mut cache = state.cache.lock().unwrap();
        cache.get(&player_link).cloned()
    };
    if let Some(cached) = cached {
        tracing::debug!(%player_link, bytes = cached.body.len(), "serving cached response");
        return Ok(cached.into_response());
    }

    let url = format!("{UPSTREAM_PREFIX}{player_link}");
    let should_patch =
        player_link.starts_with("index-") || player_link.starts_with("player-vendor-");
    tracing::debug!(%player_link, should_patch, "fetching from upstream");

    let req = state.client.get(&url);
    let req = if let Some(user_agent) = user_agent {
        req.header(header::USER_AGENT, user_agent.as_str())
    } else {
        req
    };

    let res = req.send().await?;
    let status = res.status();

    let header_keys = [header::CONTENT_TYPE, header::CACHE_CONTROL, header::EXPIRES];
    let headers = HeaderMap::from_iter(header_keys.into_iter().filter_map(|key| {
        res.headers()
            .get(&key)
            .map(|header_value| (key, header_value.clone()))
    }));

    let body = res.bytes().await?;
    tracing::debug!(%status, bytes = body.len(), "upstream response");

    let body = if status.is_success() {
        rewrite_shared_module_imports(body)
    } else {
        body
    };

    let body = match (should_patch, status.is_success()) {
        (true, true) => patch_player_bundle(&player_link, body),
        (true, false) => {
            tracing::warn!(%player_link, %status, "skipping patch, non-success status");
            body
        }
        _ => body,
    };

    let cached: Cached = Arc::new(CachedResponse {
        status,
        headers,
        body,
    });
    if status.is_success() {
        state
            .cache
            .lock()
            .unwrap()
            .put(player_link.clone(), cached.clone());
        tracing::debug!(%player_link, %status, bytes = cached.body.len(), "served and cached");
    } else {
        tracing::warn!(%player_link, %status, "served without caching, non-success status");
    }

    Ok(cached.into_response())
}

fn rewrite_shared_module_imports(body: Bytes) -> Bytes {
    let Ok(text) = std::str::from_utf8(&body) else {
        return body;
    };

    // vendor·player-vendor 는 패치 서버 상대 경로로 남겨 플레이어 번들 그래프가
    // 패치된 player-vendor 한 인스턴스만 쓰도록 하고, 나머지 공통 모듈만 업스트림
    // 절대 URL 로 통일해 중복 인스턴스를 막는다.
    match SHARED_MODULE_IMPORTS.replace_all(text, |caps: &regex::Captures| {
        format!(
            "{}{}{UPSTREAM_PREFIX}{}{}",
            &caps[1], &caps[2], &caps[3], &caps[4]
        )
    }) {
        Cow::Borrowed(_) => body,
        Cow::Owned(rewritten) => rewritten.into(),
    }
}

fn patch_player_bundle(player_link: &str, body: Bytes) -> Bytes {
    let Ok(text) = std::str::from_utf8(&body) else {
        tracing::warn!(%player_link, "body is not valid utf-8, skipping patch");
        return body;
    };

    let patches: &[Patch] = if player_link.starts_with("player-vendor-") {
        PLAYER_VENDOR_PATCHES.as_slice()
    } else {
        PLAYER_PATCHES.as_slice()
    };

    let mut patched = Cow::Borrowed(text);
    let mut counts = Vec::with_capacity(patches.len());
    for patch in patches.iter() {
        let mut count = 0u32;
        let replaced = patch
            .pattern
            .replace_all(&patched, |caps: &regex::Captures| {
                count += 1;
                let mut expanded = String::new();
                caps.expand(patch.replacement, &mut expanded);
                expanded
            });

        let Cow::Owned(replaced) = replaced else {
            tracing::warn!(%player_link, patch = patch.name, "no match, bundle may have changed");
            continue;
        };
        counts.push(format!("{}={}", patch.name, count));
        patched = Cow::Owned(replaced);
    }

    tracing::info!(%player_link, counts = counts.join(" "), "applied patches");
    let mut patched = patched.into_owned();
    if player_link.starts_with("index-") {
        patched.push_str(RUNTIME_SCRIPT);
    }
    patched.into()
}

struct AppError(anyhow::Error);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!("{:?}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
    }
}

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        Self(err.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_imports_keep_player_modules_on_proxy_and_upstream_the_rest() {
        let source = r#"import{s as e}from"./rolldown-runtime-CJJwijRH.js";
import { x } from './common-vendor-pcHQV1G2.js';
import "./player-vendor-BYg0wCyN.js";
import(`./vendor-DQYi7KBW.js`);
import ( './date-vendor-DhkCJ9xZ.js' );"#;
        let expected = format!(
            r#"import{{s as e}}from"{UPSTREAM_PREFIX}rolldown-runtime-CJJwijRH.js";
import {{ x }} from '{UPSTREAM_PREFIX}common-vendor-pcHQV1G2.js';
import "./player-vendor-BYg0wCyN.js";
import(`./vendor-DQYi7KBW.js`);
import ( '{UPSTREAM_PREFIX}date-vendor-DhkCJ9xZ.js' );"#
        );
        let rewritten = rewrite_shared_module_imports(Bytes::from_static(source.as_bytes()));

        assert_eq!(rewritten.as_ref(), expected.as_bytes());
        assert_eq!(rewrite_shared_module_imports(rewritten.clone()), rewritten);
    }

    #[test]
    fn application_chunks_and_preload_keys_keep_their_paths() {
        let source = r#"import{A as y}from"./index-C4sif-4p.js";
import(`./clipEditor-mBXHumwk.js`);
import(`./strings-ko_kr-CYa8lLdQ.js`);
const deps=["static/js/vendor-DQYi7KBW.js","static/css/vendor-DVDNLy6N.css"];
const path="./vendor-DQYi7KBW.js";
import(`./vendor-${version}.js`);"#;
        let body = Bytes::from_static(source.as_bytes());

        assert_eq!(rewrite_shared_module_imports(body.clone()), body);
    }
}
