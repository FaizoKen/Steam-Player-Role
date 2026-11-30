use std::sync::Arc;

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use axum_extra::extract::cookie::{Cookie, CookieJar};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::AppError;
use crate::services::quota::Class;
use crate::services::session;
use crate::services::sync::PlayerSyncEvent;
use crate::AppState;

const SESSION_COOKIE: &str = "rl_session";

fn get_session(jar: &CookieJar, secret: &str) -> Result<(String, String), AppError> {
    let cookie = jar.get(SESSION_COOKIE).ok_or(AppError::Unauthorized)?;
    session::verify_session(cookie.value(), secret).ok_or(AppError::Unauthorized)
}

fn derive_origin(base_url: &str) -> String {
    if let Some(scheme_end) = base_url.find("://") {
        let after_scheme = scheme_end + 3;
        if let Some(path_slash) = base_url[after_scheme..].find('/') {
            return base_url[..after_scheme + path_slash].to_string();
        }
    }
    base_url.to_string()
}

/// Steam's OpenID endpoint — the only provider a callback may come from.
const STEAM_OPENID: &str = "https://steamcommunity.com/openid/login";

/// A Discord snowflake (the verify page's `?guild=`), or nothing.
fn valid_guild(g: Option<&str>) -> Option<&str> {
    g.filter(|g| (5..=25).contains(&g.len()) && g.bytes().all(|b| b.is_ascii_digit()))
}

/// The verify page, keeping its server context, with an outcome it explains:
/// `linked=true`, or `error=<message>` (shown in its red message box). Every
/// step of the Steam round trip lands here — a raw JSON error in a browser tab
/// is a dead end for a member.
fn back_to_verify(base_url: &str, guild: Option<&str>, outcome: Result<(), &str>) -> Response {
    let mut url = format!("{base_url}/verify?");
    if let Some(g) = guild {
        url.push_str(&format!("guild={g}&"));
    }
    match outcome {
        Ok(()) => url.push_str("linked=true"),
        Err(msg) => url.push_str(&format!("error={}", urlencoding::encode(msg))),
    }
    Redirect::temporary(&url).into_response()
}

/// Whether a Steam OpenID assertion is Steam's, about one identity, and
/// addressed to this plugin's callback. Origin + path are compared, so Steam
/// re-encoding our `?guild=` can't fail it.
fn assertion_is_ours(
    base_url: &str,
    op_endpoint: Option<&str>,
    claimed_id: &str,
    identity: Option<&str>,
    return_to: Option<&str>,
) -> bool {
    let want = reqwest::Url::parse(&format!("{base_url}/verify/callback")).ok();
    let got = return_to.and_then(|r| reqwest::Url::parse(r).ok());
    let addressed_to_us = got
        .zip(want)
        .is_some_and(|(got, want)| got.origin() == want.origin() && got.path() == want.path());
    op_endpoint == Some(STEAM_OPENID) && identity == Some(claimed_id) && addressed_to_us
}

/// Seconds a member must wait between two role re-syncs from the verify page.
const SYNC_COOLDOWN_SECS: u64 = 60;

pub fn render_verify_page(base_url: &str) -> String {
    let login_url = format!("{base_url}/verify/login");

    format!(
        r##"<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Steam Player Roles - Link Account</title>
    <link rel="icon" href="{base_url}/favicon.ico" type="image/x-icon">
    <meta name="description" content="Link your Discord account with your Steam profile to automatically receive server roles based on your Steam data.">
    <meta property="og:type" content="website">
    <meta property="og:title" content="Steam Player Roles - Link Account">
    <meta property="og:description" content="Link your Discord account with your Steam profile to automatically receive server roles based on your Steam data.">
    <meta property="og:url" content="{base_url}/verify">
    <meta name="theme-color" content="#1b2838">
    <style>
        * {{ box-sizing: border-box; margin: 0; padding: 0; }}
        body {{ font-family: system-ui, -apple-system, sans-serif; max-width: 580px; margin: 0 auto; padding: 32px 20px; background: #1b2838; color: #c7d5e0; min-height: 100vh; }}
        h1 {{ color: #66c0f4; font-size: 24px; margin-bottom: 4px; }}
        h2 {{ color: #fff; font-size: 17px; margin-bottom: 14px; }}
        p {{ line-height: 1.6; margin: 6px 0; font-size: 14px; }}
        a {{ color: #66c0f4; }}
        .subtitle {{ color: #7a8a99; font-size: 14px; margin-bottom: 20px; }}
        .card {{ background: #2a475e; padding: 22px; border-radius: 10px; margin: 14px 0; border: 1px solid #3a6186; }}
        .btn {{ display: inline-flex; align-items: center; gap: 8px; padding: 10px 22px; color: #fff; text-decoration: none; border-radius: 6px; font-size: 14px; font-weight: 500; border: none; cursor: pointer; font-family: inherit; transition: background .15s; }}
        .btn-discord {{ background: #5865f2; }}
        .btn-discord:hover {{ background: #4752c4; }}
        .btn-steam {{ background: #588a1b; }}
        .btn-steam:hover {{ background: #4a7516; }}
        .btn-danger {{ background: transparent; color: #f87171; border: 1px solid #7f1d1d; font-size: 13px; padding: 8px 16px; }}
        .btn-danger:hover {{ background: #7f1d1d33; }}
        .btn:disabled {{ opacity: .5; cursor: default; }}
        .warn-card {{ background: #1c1208; border: 1px solid #422006; color: #fbbf24; padding: 14px 16px; border-radius: 8px; margin: 12px 0; font-size: 13px; line-height: 1.6; }}
        .warn-card strong {{ color: #fcd34d; }}
        .warn-card a {{ color: #fcd34d; }}
        .badge {{ display: inline-block; padding: 3px 10px; border-radius: 20px; font-size: 12px; font-weight: 500; }}
        .badge-ok {{ background: #052e16; color: #4ade80; border: 1px solid #14532d; }}
        .msg {{ padding: 10px 14px; border-radius: 6px; margin: 12px 0; font-size: 13px; line-height: 1.5; }}
        .msg-error {{ background: #1c0a0a; color: #fca5a5; border: 1px solid #7f1d1d; }}
        .msg-success {{ background: #052e16; color: #86efac; border: 1px solid #14532d; }}
        .info-row {{ display: flex; align-items: center; gap: 8px; margin: 6px 0; font-size: 14px; }}
        .info-row .label {{ color: #7a8a99; min-width: 80px; }}
        .info-row .val {{ color: #66c0f4; font-weight: 600; }}
        .actions {{ display: flex; gap: 8px; margin-top: 16px; flex-wrap: wrap; }}
        .hidden {{ display: none !important; }}
        .divider {{ border: none; border-top: 1px solid #3a6186; margin: 16px 0; }}
        .trust-note {{ font-size: 13px; color: #8f9bab; background: #1b2838; border-left: 3px solid #66c0f4; padding: 10px 14px; border-radius: 0 6px 6px 0; margin: 10px 0; line-height: 1.6; }}
        .trust-note strong {{ color: #c7d5e0; }}
        .btn-logout {{ background: transparent; color: #8f9bab; border: 1px solid #3a6186; padding: 5px 12px; border-radius: 6px; font-size: 12px; cursor: pointer; font-family: inherit; transition: all .15s; }}
        .btn-logout:hover {{ color: #f87171; border-color: #7f1d1d; background: #7f1d1d22; }}
        .guild-ctx {{ display: none; align-items: center; gap: 10px; background: #052e16; border: 1px solid #14532d; color: #86efac; padding: 8px 14px; border-radius: 8px; margin: 12px 0 6px; font-size: 13px; line-height: 1.5; }}
        .guild-ctx.show {{ display: flex; }}
        .guild-ctx.warn {{ background: #1c1208; border-color: #422006; color: #fbbf24; }}
        .guild-ctx .gctx-icon {{ flex-shrink: 0; }}
        .guild-ctx .gctx-name {{ color: #fff; font-weight: 600; }}
    </style>
</head>
<body>
    <div style="display:flex; align-items:center; justify-content:space-between; margin-bottom:4px;">
        <div style="display:flex; align-items:center; gap:10px;">
            <h1 style="margin:0;">Steam Player Roles</h1>
            <span style="font-size:11px; color:#7a8a99; background:#1b2838; padding:2px 8px; border-radius:4px;">Powered by <a href="https://rolelogic.faizo.net" target="_blank" rel="noopener" style="color:#66c0f4; text-decoration:none;">RoleLogic</a></span>
        </div>
        <button id="logout-btn" class="btn-logout hidden" onclick="doLogout()">Logout</button>
    </div>
    <p class="subtitle">Link your Discord account with your Steam profile to automatically receive server roles.</p>

    <!-- Server context banner: only shown when ?guild=<id> is present. -->
    <div id="guild-ctx" class="guild-ctx">
        <svg class="gctx-icon" width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>
        <span id="guild-ctx-text"></span>
    </div>

    <div id="loading-section" class="card"><p style="color: #7a8a99;">Loading...</p></div>

    <div id="login-section" class="card hidden">
        <h2>Step 1: Sign in with Discord</h2>
        <p>Sign in so we know which Discord account to assign roles to.</p>
        <p class="trust-note">We request the <strong>identify</strong> and <strong>guilds</strong> scopes — we cannot read your messages, join servers, or access anything else on your account.</p>
        <div class="actions">
            <a href="{login_url}" class="btn btn-discord">
                <svg width="20" height="15" viewBox="0 0 71 55" fill="white"><path d="M60.1 4.9A58.5 58.5 0 0045.4.2a.2.2 0 00-.2.1 40.8 40.8 0 00-1.8 3.7 54 54 0 00-16.2 0A37.3 37.3 0 0025.4.3a.2.2 0 00-.2-.1A58.4 58.4 0 0010.6 4.9a.2.2 0 00-.1.1C1.5 18 -.9 30.6.3 43a.2.2 0 00.1.2 58.7 58.7 0 0017.7 9 .2.2 0 00.3-.1 42 42 0 003.6-5.9.2.2 0 00-.1-.3 38.6 38.6 0 01-5.5-2.6.2.2 0 01 0-.4l1.1-.9a.2.2 0 01.2 0 41.9 41.9 0 0035.6 0 .2.2 0 01.2 0l1.1.9a.2.2 0 010 .3 36.3 36.3 0 01-5.5 2.7.2.2 0 00-.1.3 47.2 47.2 0 003.6 5.9.2.2 0 00.3.1A58.5 58.5 0 0070.3 43a.2.2 0 00.1-.2c1.4-14.7-2.4-27.5-10.2-38.8a.2.2 0 00-.1 0zM23.7 35.3c-3.4 0-6.1-3.1-6.1-6.8s2.7-6.9 6.1-6.9 6.2 3.1 6.1 6.9c0 3.7-2.7 6.8-6.1 6.8zm22.6 0c-3.4 0-6.1-3.1-6.1-6.8s2.7-6.9 6.1-6.9 6.2 3.1 6.1 6.9c0 3.7-2.7 6.8-6.1 6.8z"/></svg>
                Login with Discord
            </a>
        </div>
    </div>

    <div id="linked-section" class="card hidden">
        <div style="display:flex; align-items:center; gap:10px; margin-bottom:14px;">
            <h2 style="margin:0;">Account Linked</h2>
            <span class="badge badge-ok">Verified</span>
        </div>
        <div class="info-row"><span class="label">Steam</span> <span class="val" id="linked-steam"></span></div>
        <div class="info-row"><span class="label">Discord</span> <span class="val" id="linked-discord" style="color:#8f9bab;font-weight:400;font-size:13px;"></span></div>
        <div id="privacy-warning" class="warn-card hidden">
            <p id="privacy-games" style="margin:0 0 8px;"><strong>Your Steam game details are private</strong> — set them to public, then re-check. Game-based roles (ownership, playtime, achievements) can't be verified while your game details are hidden.</p>
            <p id="privacy-profile" class="hidden" style="margin:0 0 8px;"><strong>Your Steam profile is private</strong> — set it to public, then re-check. Roles based on your games, account age, country or Steam groups can't be verified while it's hidden.</p>
            <p style="margin:0 0 12px;">Steam → <a href="https://steamcommunity.com/my/edit/settings" target="_blank" rel="noopener">Privacy Settings</a> → set <strong id="privacy-setting">Game details</strong> to Public.</p>
            <button id="recheck-btn" class="btn btn-steam" onclick="doRecheck()">Re-check</button>
        </div>
        <p style="color:#4ade80; margin-top:12px; font-size:13px;">Your roles are assigned automatically based on your Steam data.</p>
        <p style="margin-top:14px; font-size:13px; color:#8f9bab;">
            Receiving Steam roles in servers you didn't intend?
            <a href="/auth/my_servers?from=/steam-player-role/verify" style="color:#66c0f4;">Choose which servers receive roles →</a>
        </p>
        <hr class="divider">
        <div class="actions">
            <button class="btn btn-danger" onclick="doUnlink()">Unlink Account</button>
        </div>
    </div>

    <div id="steam-section" class="card hidden">
        <h2>Step 2: Link Your Steam Account</h2>
        <p>Signed in as <span id="steam-discord" style="color:#66c0f4;"></span></p>
        <p style="margin-bottom:12px;">Click below to sign in via Steam. You'll be redirected to Steam's login page and then back here.</p>
        <p class="trust-note">Steam uses OpenID authentication — we never see your Steam password. We only receive your public Steam ID to link with your Discord account.</p>
        <div class="actions">
            <a href="{base_url}/verify/steam" class="btn btn-steam">
                <svg width="20" height="20" viewBox="0 0 256 259" fill="white"><path d="M128.2 0C58.5 0 1.6 53.9.1 122.5l68.8 28.4a36.2 36.2 0 0 1 20.5-6.3h1.9l30.7-44.4v-.7c0-27 22-49 49-49s49 22 49 49-22 49-49 49h-1.1l-43.7 31.2v1.4c0 20.3-16.5 36.8-36.8 36.8a37 37 0 0 1-36.5-31.5L3.5 162.3C18.9 217 67.8 258.6 128.2 258.6c71.5 0 127.8-57.5 127.8-129.3C256 57.5 199.7 0 128.2 0z"/></svg>
                Link Steam Account
            </a>
        </div>
    </div>

    <div id="msg" class="hidden"></div>

    <noscript><p style="color:#f87171; margin-top:20px;">JavaScript is required.</p></noscript>

    <script>
    const API = '{base_url}';
    const PLUGIN_SLUG = 'steam-player-role';

    // Optional ?guild=<id> tells us the user came from a per-guild verify
    // link an admin shared in their Discord. Used to (a) show a contextual
    // banner and (b) auto-clear any existing opt-out (per-plugin + master)
    // once they're authenticated.
    const guildId = (() => {{
        try {{
            const v = new URLSearchParams(window.location.search).get('guild');
            return v && /^[0-9]{{5,25}}$/.test(v) ? v : '';
        }} catch (e) {{ return ''; }}
    }})();

    // Preserve the guild context across the Discord OAuth round-trip, and
    // across Steam's sign-in (the plugin carries it on Steam's return_to).
    (function patchLoginHref() {{
        if (!guildId) return;
        const link = document.querySelector('#login-section a.btn-discord');
        if (link) {{
            const returnTo = '/steam-player-role/verify?guild=' + encodeURIComponent(guildId);
            link.href = '/auth/login?return_to=' + encodeURIComponent(returnTo);
        }}
        const steam = document.querySelector('#steam-section a.btn-steam');
        if (steam) steam.href = API + '/verify/steam?guild=' + encodeURIComponent(guildId);
    }})();

    async function api(method, path, body) {{
        const opts = {{ method, headers: {{}}, credentials: 'include' }};
        if (body) {{
            opts.headers['Content-Type'] = 'application/json';
            opts.body = JSON.stringify(body);
        }}
        const res = await fetch(API + path, opts);
        const data = await res.json();
        if (!res.ok) throw new Error(data.error || 'Request failed');
        return data;
    }}

    // Gateway-absolute helper for /auth/* (cookie-authed via rl_session).
    async function gatewayApi(method, path, body) {{
        const opts = {{ method, headers: {{}}, credentials: 'include' }};
        if (body) {{
            opts.headers['Content-Type'] = 'application/json';
            opts.body = JSON.stringify(body);
        }}
        const res = await fetch(path, opts);
        const data = await res.json().catch(() => ({{}}));
        if (!res.ok) throw new Error(data.error || 'Request failed');
        return data;
    }}

    function showSection(id) {{
        ['loading-section','login-section','linked-section','steam-section'].forEach(s =>
            document.getElementById(s).classList.add('hidden')
        );
        document.getElementById(id).classList.remove('hidden');
    }}

    function showMsg(text, type) {{
        const el = document.getElementById('msg');
        el.className = 'msg msg-' + type;
        el.textContent = text;
        el.classList.remove('hidden');
        if (type === 'success') setTimeout(() => el.classList.add('hidden'), 6000);
    }}

    function clearMsg() {{ document.getElementById('msg').classList.add('hidden'); }}

    function showGuildCtx(text, isWarning) {{
        const el = document.getElementById('guild-ctx');
        document.getElementById('guild-ctx-text').innerHTML = text;
        el.classList.toggle('warn', !!isWarning);
        el.classList.add('show');
    }}

    // Resolve guildId → display name via the gateway, then clear any
    // opt-out blocking this plugin from assigning roles in that server.
    async function applyGuildContext() {{
        if (!guildId) return;
        let prefs;
        try {{
            prefs = await gatewayApi('GET', '/auth/preferences?ensure_guild=' + encodeURIComponent(guildId));
        }} catch (e) {{
            return;
        }}
        const g = (prefs.guilds || []).find(x => x.guild_id === guildId);
        if (!g) {{
            showGuildCtx("You're not in that server yet — join it on Discord, then refresh.", true);
            return;
        }}
        const safeName = (g.guild_name || '(unnamed server)')
            .replace(/[&<>"']/g, c => ({{'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}})[c]);
        const wasDisabled = g.master_optout || (g.plugin_optouts || []).includes(PLUGIN_SLUG);
        try {{
            if (g.master_optout) {{
                await gatewayApi('POST', '/auth/preferences', {{
                    guild_id: guildId, plugin: null, enabled: true,
                }});
            }}
            if ((g.plugin_optouts || []).includes(PLUGIN_SLUG)) {{
                await gatewayApi('POST', '/auth/preferences', {{
                    guild_id: guildId, plugin: PLUGIN_SLUG, enabled: true,
                }});
            }}
        }} catch (e) {{
            // Even if clear failed, still show the banner.
        }}
        const nameHtml = '<span class="gctx-name">' + safeName + '</span>';
        if (wasDisabled) {{
            showGuildCtx(isLinked
                ? 'Enabled Steam roles for ' + nameHtml + ' — roles apply on the next sync.'
                : 'Enabled Steam roles for ' + nameHtml + ' — finish linking below to receive roles.');
        }} else {{
            showGuildCtx(isLinked
                ? 'Steam roles are active in ' + nameHtml + '.'
                : 'Once linked, Steam roles will apply in ' + nameHtml + '.');
        }}
    }}

    let currentName = '';
    let isLinked = false;

    async function init() {{
        try {{
            const s = await api('GET', '/verify/status');
            currentName = s.display_name || '';
            isLinked = !!s.linked;
            document.getElementById('logout-btn').classList.remove('hidden');
            if (s.linked) {{
                document.getElementById('linked-steam').textContent = s.steam_name || s.linked;
                document.getElementById('linked-discord').textContent = s.display_name;
                // A private profile hides more than the games (account age,
                // country, groups), so it gets its own wording.
                const profilePrivate = s.profile_public === false;
                document.getElementById('privacy-profile').classList.toggle('hidden', !profilePrivate);
                document.getElementById('privacy-games').classList.toggle('hidden', profilePrivate);
                document.getElementById('privacy-setting').textContent = profilePrivate ? 'My profile and Game details' : 'Game details';
                document.getElementById('privacy-warning').classList.toggle('hidden', !profilePrivate && s.library_visible !== false);
                showSection('linked-section');
            }} else {{
                document.getElementById('steam-discord').textContent = s.display_name;
                showSection('steam-section');
            }}
            // Session is valid — apply per-guild side effects (if any), then
            // let a linked member's roles catch up with the server they came
            // from (cached data, no Steam calls; at most once a minute).
            applyGuildContext().finally(() => {{
                if (isLinked) api('POST', '/verify/sync').catch(() => {{}});
            }});
            if (justLinked) showMsg('Steam account linked — your roles arrive within a minute.', 'success');
        }} catch (e) {{
            showSection('login-section');
        }}
    }}

    async function doLogout() {{
        clearMsg();
        try {{
            await api('POST', '/verify/logout');
            document.getElementById('logout-btn').classList.add('hidden');
            showSection('login-section');
            showMsg('Logged out.', 'success');
        }} catch (e) {{ showMsg(e.message, 'error'); }}
    }}

    async function doRecheck() {{
        clearMsg();
        const btn = document.getElementById('recheck-btn');
        btn.disabled = true;
        try {{
            await api('POST', '/verify/recheck');
            showMsg('Re-check queued — your Steam data refreshes within a minute. Reload this page afterwards.', 'success');
        }} catch (e) {{
            showMsg(e.message, 'error');
            btn.disabled = false;
        }}
    }}

    async function doUnlink() {{
        clearMsg();
        if (!confirm('Unlink your Steam account? You will lose all assigned roles.')) return;
        try {{
            await api('POST', '/verify/unlink');
            document.getElementById('steam-discord').textContent = currentName;
            showSection('steam-section');
            showMsg('Account unlinked.', 'success');
        }} catch (e) {{ showMsg(e.message, 'error'); }}
    }}

    // Check for callback result. The URL keeps its ?guild= so a reload stays
    // on this server's page.
    const params = new URLSearchParams(window.location.search);
    const cleanUrl = window.location.pathname + (guildId ? '?guild=' + encodeURIComponent(guildId) : '');
    const justLinked = params.get('linked') === 'true';
    if (justLinked) {{
        window.history.replaceState({{}}, '', cleanUrl);
    }} else if (params.get('error')) {{
        const err = params.get('error');
        window.history.replaceState({{}}, '', cleanUrl);
        setTimeout(() => showMsg(err, 'error'), 100);
    }}

    init();
    </script>
</body>
</html>"##
    )
}

pub async fn verify_page(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        state.verify_html.clone(),
    )
}

pub async fn login(State(_state): State<Arc<AppState>>) -> Response {
    let return_to = "/steam-player-role/verify";
    let url = format!("/auth/login?return_to={}", urlencoding::encode(return_to));
    Redirect::temporary(&url).into_response()
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
) -> Result<Json<Value>, AppError> {
    let (discord_id, display_name) = get_session(&jar, &state.config.session_secret)?;

    let account = sqlx::query_as::<_, (String, Option<String>, Option<bool>, Option<i32>)>(
        "SELECT la.steam_id, la.steam_name, uc.library_visible, \
         (uc.profile_data->>'communityvisibilitystate')::int \
         FROM linked_accounts la \
         LEFT JOIN user_cache uc ON uc.steam_id = la.steam_id \
         WHERE la.discord_id = $1",
    )
    .bind(&discord_id)
    .fetch_optional(&state.pool)
    .await?;

    Ok(Json(json!({
        "discord_id": discord_id,
        "display_name": display_name,
        "linked": account.as_ref().map(|a| &a.0),
        "steam_name": account.as_ref().and_then(|a| a.1.as_ref()),
        // Default true: no cache row yet means "not checked", not "private".
        "library_visible": account.as_ref().map_or(true, |a| a.2.unwrap_or(true)),
        // Steam's communityvisibilitystate: 3 is public; anything else hides
        // the account's creation date, country and groups. Unknown (not
        // fetched yet) counts as public, like library_visible.
        "profile_public": account.as_ref().map_or(true, |a| a.3.is_none_or(|v| v == 3)),
    })))
}

/// Queue an immediate Steam data refresh for the linked account (the verify
/// page's "Re-check" button after fixing privacy settings). The DB-side
/// guard rate-limits it to once per 5 minutes per user.
pub async fn recheck(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
) -> Result<Json<Value>, AppError> {
    let (discord_id, _) = get_session(&jar, &state.config.session_secret)?;

    let steam_id = sqlx::query_scalar::<_, String>(
        "SELECT steam_id FROM linked_accounts WHERE discord_id = $1",
    )
    .bind(&discord_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or(AppError::NotFound("No linked account found".into()))?;

    // next_fetch_at = epoch jumps the front of the refresh queue (ordered by
    // next_fetch_at ASC) — under a backlog "now()" would land BEHIND every
    // already-overdue row.
    let result = sqlx::query(
        "UPDATE user_cache SET next_fetch_at = to_timestamp(0), recheck_requested_at = now() \
         WHERE steam_id = $1 \
           AND (recheck_requested_at IS NULL OR recheck_requested_at <= now() - INTERVAL '5 minutes')",
    )
    .bind(&steam_id)
    .execute(&state.pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::TooManyRequests(
            "Re-check already requested — try again in a few minutes.".into(),
        ));
    }

    tracing::info!(discord_id, steam_id, "Manual re-check queued");

    Ok(Json(json!({"success": true})))
}

/// Re-evaluate a linked member's roles from their cached Steam data — no
/// Steam calls. The verify page sends this once it has told the gateway
/// which server the member came from (`?guild=` → `ensure_guild`), so a
/// member who linked Steam for one server and later joins another gets that
/// server's roles now, not at their next data refresh (which, for a stable
/// account, can be days away). At most once a minute per member.
pub async fn sync_roles(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
) -> Result<Json<Value>, AppError> {
    let (discord_id, _) = get_session(&jar, &state.config.session_secret)?;

    let linked = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM linked_accounts WHERE discord_id = $1)",
    )
    .bind(&discord_id)
    .fetch_one(&state.pool)
    .await?;
    if !linked {
        return Err(AppError::NotFound("No linked account found".into()));
    }

    {
        let mut last = state.verify_syncs.lock().await;
        let now = std::time::Instant::now();
        let cooldown = std::time::Duration::from_secs(SYNC_COOLDOWN_SECS);
        last.retain(|_, at| now.duration_since(*at) < cooldown);
        if last.contains_key(&discord_id) {
            return Ok(Json(json!({"queued": false})));
        }
        last.insert(discord_id.clone(), now);
    }

    let _ = state
        .player_sync_tx
        .send(PlayerSyncEvent::PlayerUpdated {
            discord_id: discord_id.clone(),
        })
        .await;

    Ok(Json(json!({"queued": true})))
}

#[derive(Deserialize)]
pub struct SteamLoginQuery {
    guild: Option<String>,
}

/// Redirect to Steam OpenID login
pub async fn steam_login(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
    Query(query): Query<SteamLoginQuery>,
) -> Result<Response, AppError> {
    let base = &state.config.base_url;
    let guild = valid_guild(query.guild.as_deref());
    let Ok((discord_id, _)) = get_session(&jar, &state.config.session_secret) else {
        // Signed out (or the session lapsed): the verify page starts at step 1.
        return Ok(back_to_verify(
            base,
            guild,
            Err("Sign in with Discord first."),
        ));
    };

    // Check if already linked
    let existing = sqlx::query_scalar::<_, String>(
        "SELECT steam_id FROM linked_accounts WHERE discord_id = $1",
    )
    .bind(&discord_id)
    .fetch_optional(&state.pool)
    .await?;

    if existing.is_some() {
        return Ok(back_to_verify(
            base,
            guild,
            Err("You already have a linked Steam account. Unlink it first."),
        ));
    }

    // Generate nonce for replay protection
    let nonce: String = {
        use rand::Rng;
        let mut rng = rand::thread_rng();
        (0..32)
            .map(|_| format!("{:02x}", rng.gen::<u8>()))
            .collect()
    };

    let expires = chrono::Utc::now() + chrono::Duration::minutes(15);

    // Clean up old sessions and create new one
    sqlx::query("DELETE FROM verification_sessions WHERE discord_id = $1")
        .bind(&discord_id)
        .execute(&state.pool)
        .await?;

    sqlx::query(
        "INSERT INTO verification_sessions (discord_id, nonce, expires_at) VALUES ($1, $2, $3)",
    )
    .bind(&discord_id)
    .bind(&nonce)
    .bind(expires)
    .execute(&state.pool)
    .await?;

    // The server context rides through Steam on return_to (Steam signs it),
    // so the member lands back on their server's verify page.
    let return_to = match guild {
        Some(g) => format!("{base}/verify/callback?guild={g}"),
        None => format!("{base}/verify/callback"),
    };
    let realm = derive_origin(base);

    let steam_url = format!(
        "{STEAM_OPENID}?\
         openid.ns=http://specs.openid.net/auth/2.0\
         &openid.mode=checkid_setup\
         &openid.return_to={}\
         &openid.realm={}\
         &openid.identity=http://specs.openid.net/auth/2.0/identifier_select\
         &openid.claimed_id=http://specs.openid.net/auth/2.0/identifier_select",
        urlencoding::encode(&return_to),
        urlencoding::encode(&realm),
    );

    Ok(Redirect::temporary(&steam_url).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    /// Our own `?guild=` on return_to (steam_login), not an OpenID field.
    guild: Option<String>,
    #[serde(rename = "openid.mode")]
    openid_mode: Option<String>,
    #[serde(rename = "openid.claimed_id")]
    openid_claimed_id: Option<String>,
    #[serde(rename = "openid.sig")]
    openid_sig: Option<String>,
    #[serde(rename = "openid.signed")]
    openid_signed: Option<String>,
    #[serde(rename = "openid.assoc_handle")]
    openid_assoc_handle: Option<String>,
    #[serde(rename = "openid.ns")]
    openid_ns: Option<String>,
    #[serde(rename = "openid.op_endpoint")]
    openid_op_endpoint: Option<String>,
    #[serde(rename = "openid.response_nonce")]
    openid_response_nonce: Option<String>,
    #[serde(rename = "openid.return_to")]
    openid_return_to: Option<String>,
    #[serde(rename = "openid.identity")]
    openid_identity: Option<String>,
}

/// Steam OpenID callback — validates the response and links the account
pub async fn callback(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, AppError> {
    let base = state.config.base_url.clone();
    let guild = valid_guild(query.guild.as_deref()).map(str::to_string);
    let back = |outcome: Result<(), &str>| back_to_verify(&base, guild.as_deref(), outcome);

    let Ok((discord_id, _)) = get_session(&jar, &state.config.session_secret) else {
        return Ok(back(Err(
            "Your sign-in expired. Sign in with Discord again, then link Steam.",
        )));
    };

    if query.openid_mode.as_deref() == Some("cancel") {
        return Ok(back(Err(
            "Steam sign-in was cancelled. Link Steam to try again.",
        )));
    }

    // Extract SteamID64 from claimed_id
    let Some(steam_id) = query
        .openid_claimed_id
        .as_deref()
        .and_then(|c| c.strip_prefix("https://steamcommunity.com/openid/id/"))
        .filter(|id| id.len() == 17 && id.bytes().all(|b| b.is_ascii_digit()))
    else {
        return Ok(back(Err(
            "Steam didn't return a valid Steam ID. Please try again.",
        )));
    };
    let claimed_id = query.openid_claimed_id.as_deref().unwrap_or_default();

    // The assertion must be Steam's, about the same identity, and addressed to
    // US. Steam's check_authentication confirms only that Steam signed it — a
    // sign-in Steam issued to another site (return_to elsewhere) is signed
    // too, and replayed here it would link that member's Steam account to
    // whoever replayed it.
    if !assertion_is_ours(
        &base,
        query.openid_op_endpoint.as_deref(),
        claimed_id,
        query.openid_identity.as_deref(),
        query.openid_return_to.as_deref(),
    ) {
        tracing::warn!(
            discord_id,
            "Steam OpenID assertion not addressed to this plugin"
        );
        return Ok(back(Err("Steam authentication failed. Please try again.")));
    }

    // Verify the response with Steam's check_authentication endpoint
    let verify_params = [
        ("openid.ns", query.openid_ns.as_deref().unwrap_or("")),
        ("openid.mode", "check_authentication"),
        ("openid.sig", query.openid_sig.as_deref().unwrap_or("")),
        (
            "openid.signed",
            query.openid_signed.as_deref().unwrap_or(""),
        ),
        (
            "openid.assoc_handle",
            query.openid_assoc_handle.as_deref().unwrap_or(""),
        ),
        (
            "openid.op_endpoint",
            query.openid_op_endpoint.as_deref().unwrap_or(""),
        ),
        ("openid.claimed_id", claimed_id),
        (
            "openid.identity",
            query.openid_identity.as_deref().unwrap_or(""),
        ),
        (
            "openid.response_nonce",
            query.openid_response_nonce.as_deref().unwrap_or(""),
        ),
        (
            "openid.return_to",
            query.openid_return_to.as_deref().unwrap_or(""),
        ),
    ];

    let body = match state
        .http
        .post(STEAM_OPENID)
        .form(&verify_params)
        .send()
        .await
    {
        Ok(resp) => resp.text().await.unwrap_or_default(),
        Err(e) => {
            tracing::warn!(
                discord_id,
                "Steam check_authentication failed: {}",
                e.without_url()
            );
            String::new()
        }
    };

    if !body.contains("is_valid:true") {
        tracing::warn!(discord_id, steam_id, "Steam OpenID validation failed");
        return Ok(back(Err("Steam authentication failed. Please try again.")));
    }

    // Verify we have a pending verification session for this user
    let session_exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM verification_sessions WHERE discord_id = $1 AND expires_at > now())",
    )
    .bind(&discord_id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);

    if !session_exists {
        return Ok(back(Err("Verification session expired. Please try again.")));
    }

    // Check if this Steam ID is already linked to another Discord user
    let steam_taken = sqlx::query_scalar::<_, String>(
        "SELECT discord_id FROM linked_accounts WHERE steam_id = $1",
    )
    .bind(steam_id)
    .fetch_optional(&state.pool)
    .await?;

    if let Some(other_discord) = steam_taken {
        if other_discord != discord_id {
            return Ok(back(Err(
                "This Steam account is already linked to another Discord user.",
            )));
        }
    }

    // Fetch Steam profile name (user is waiting on this page — interactive)
    let ids: Vec<&str> = vec![steam_id];
    let steam_name = match state
        .steam_client
        .get_player_summaries(&ids, Class::Interactive)
        .await
    {
        Ok(profiles) => profiles.first().and_then(|p| p.personaname.clone()),
        Err(_) => None,
    };

    // Link the account
    sqlx::query(
        "INSERT INTO linked_accounts (discord_id, steam_id, steam_name) VALUES ($1, $2, $3) \
         ON CONFLICT (discord_id) DO UPDATE SET steam_id = $2, steam_name = $3, linked_at = now()",
    )
    .bind(&discord_id)
    .bind(steam_id)
    .bind(&steam_name)
    .execute(&state.pool)
    .await?;

    // Create initial user_cache entry. next_fetch_at = epoch puts them at the
    // absolute front of the refresh queue (ordered by next_fetch_at ASC), so
    // the first fetch happens promptly even under a large backlog; the worker
    // also serves fresh links from the interactive quota reserve.
    sqlx::query(
        "INSERT INTO user_cache (steam_id, next_fetch_at) VALUES ($1, to_timestamp(0)) \
         ON CONFLICT (steam_id) DO UPDATE SET next_fetch_at = to_timestamp(0)",
    )
    .bind(steam_id)
    .execute(&state.pool)
    .await?;

    // Clean up verification session
    sqlx::query("DELETE FROM verification_sessions WHERE discord_id = $1")
        .bind(&discord_id)
        .execute(&state.pool)
        .await?;

    // Trigger initial data fetch + sync
    let _ = state
        .player_sync_tx
        .send(PlayerSyncEvent::AccountLinked {
            discord_id: discord_id.clone(),
        })
        .await;

    tracing::info!(discord_id, steam_id, "Steam account linked");

    Ok(back(Ok(())))
}

pub async fn logout(jar: CookieJar) -> (CookieJar, Json<Value>) {
    let cookie = Cookie::build(SESSION_COOKIE).path("/");
    let jar = jar.remove(cookie);
    (jar, Json(json!({"success": true})))
}

pub async fn unlink(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
) -> Result<Json<Value>, AppError> {
    let (discord_id, _) = get_session(&jar, &state.config.session_secret)?;

    let account = sqlx::query_as::<_, (String,)>(
        "SELECT steam_id FROM linked_accounts WHERE discord_id = $1",
    )
    .bind(&discord_id)
    .fetch_optional(&state.pool)
    .await?
    .ok_or(AppError::NotFound("No linked account found".into()))?;

    sqlx::query("DELETE FROM linked_accounts WHERE discord_id = $1")
        .bind(&discord_id)
        .execute(&state.pool)
        .await?;

    // Drop cached Steam data too: the user asked us to forget them, and an
    // orphaned always-due user_cache row would sit in the refresh scan
    // forever. Relink re-creates everything.
    sqlx::query("DELETE FROM user_cache WHERE steam_id = $1")
        .bind(&account.0)
        .execute(&state.pool)
        .await?;
    sqlx::query("DELETE FROM game_achievement_cache WHERE steam_id = $1")
        .bind(&account.0)
        .execute(&state.pool)
        .await?;
    sqlx::query("DELETE FROM app_ownership_cache WHERE steam_id = $1")
        .bind(&account.0)
        .execute(&state.pool)
        .await?;
    sqlx::query("DELETE FROM app_playtime_cache WHERE steam_id = $1")
        .bind(&account.0)
        .execute(&state.pool)
        .await?;
    // Their hours leave every playtime event's standings too.
    sqlx::query("DELETE FROM playtime_event_entries WHERE steam_id = $1")
        .bind(&account.0)
        .execute(&state.pool)
        .await?;

    let _ = state
        .player_sync_tx
        .send(PlayerSyncEvent::AccountUnlinked {
            discord_id: discord_id.clone(),
        })
        .await;

    tracing::info!(discord_id, steam_id = account.0, "Steam account unlinked");

    Ok(Json(json!({"success": true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://plugin-rolelogic.faizo.net/steam-player-role";
    const ID: &str = "https://steamcommunity.com/openid/id/76561198012345678";

    #[test]
    fn assertion_for_our_callback_is_ours() {
        let rt = format!("{BASE}/verify/callback?guild=913482057120645120");
        assert!(assertion_is_ours(
            BASE,
            Some(STEAM_OPENID),
            ID,
            Some(ID),
            Some(&rt)
        ));
        let bare = format!("{BASE}/verify/callback");
        assert!(assertion_is_ours(
            BASE,
            Some(STEAM_OPENID),
            ID,
            Some(ID),
            Some(&bare)
        ));
    }

    #[test]
    fn assertion_for_another_site_is_refused() {
        // Steam signed it, but for someone else's site: a replay.
        let other = "https://other-site.example/auth/steam/return";
        assert!(!assertion_is_ours(
            BASE,
            Some(STEAM_OPENID),
            ID,
            Some(ID),
            Some(other)
        ));
        let sibling = "https://plugin-rolelogic.faizo.net/other-plugin/verify/callback";
        assert!(!assertion_is_ours(
            BASE,
            Some(STEAM_OPENID),
            ID,
            Some(ID),
            Some(sibling)
        ));
        assert!(!assertion_is_ours(
            BASE,
            Some(STEAM_OPENID),
            ID,
            Some(ID),
            None
        ));
    }

    #[test]
    fn assertion_must_be_steams_about_one_identity() {
        let rt = format!("{BASE}/verify/callback");
        let evil = "https://evil.example/openid/login";
        assert!(!assertion_is_ours(
            BASE,
            Some(evil),
            ID,
            Some(ID),
            Some(&rt)
        ));
        let other_id = "https://steamcommunity.com/openid/id/76561198099999999";
        assert!(!assertion_is_ours(
            BASE,
            Some(STEAM_OPENID),
            ID,
            Some(other_id),
            Some(&rt)
        ));
    }

    #[test]
    fn verify_redirects_keep_the_server() {
        let r = back_to_verify(
            BASE,
            Some("913482057120645120"),
            Err("Sign in with Discord first."),
        );
        let loc = r.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(
            loc,
            format!(
                "{BASE}/verify?guild=913482057120645120&error=Sign%20in%20with%20Discord%20first."
            )
        );
        let r = back_to_verify(BASE, None, Ok(()));
        let loc = r.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(loc, format!("{BASE}/verify?linked=true"));
        assert_eq!(valid_guild(Some("12ab")), None);
        assert_eq!(
            valid_guild(Some("913482057120645120")),
            Some("913482057120645120")
        );
    }
}
