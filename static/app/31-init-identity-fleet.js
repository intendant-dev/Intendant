'use strict';

import init, { PresenceWeb } from '/wasm-web/presence_web.js';
import stationInit, { StationWeb } from '/wasm-station/station_web.js';
import * as THREE from '/three.module.min.js';

// ── Build stamp / stale-tab reload nudge ──
//
// Minted by app-html-assembler (sha256 over the manifest-ordered raw
// fragment bytes, first 16 hex chars). The daemon extracts the same value
// from its embedded artifact and serves it in /config, so a tab whose
// stamp differs is a dashboard from an OLDER served bundle — after a
// daemon upgrade, tabs left open would otherwise keep running old code
// against the new daemon indefinitely (the "stale photograph" multi-tab
// failure class).
const INTENDANT_APP_BUILD = '__INTENDANT_APP_BUILD__';

let staleBuildNudged = false;
function maybeNudgeStaleBuild(serverBuild) {
  const server = String(serverBuild || '').trim();
  // No signal (stampless daemon or config fetch without the field) is
  // never a mismatch; a placeholder-carrying page (fragment served raw in
  // dev) can't compare either.
  if (!server || INTENDANT_APP_BUILD.startsWith('__')) return;
  if (server === INTENDANT_APP_BUILD || staleBuildNudged) return;
  staleBuildNudged = true;
  console.info(`[dashboard] daemon serves build ${server}; this tab runs ${INTENDANT_APP_BUILD} — reload to update`);
  // A draft in the composer must never be reload-clobbered; hidden tabs
  // with nothing in flight self-heal invisibly.
  const reloadSafe = () =>
    !(document.getElementById('new-session-input')?.value || '').trim();
  if (document.hidden && reloadSafe()) {
    location.reload();
    return;
  }
  const banner = document.createElement('div');
  banner.id = 'ui-stale-build-banner';
  const text = document.createElement('span');
  text.textContent = 'The daemon updated — this dashboard is from an older build.';
  const btn = document.createElement('button');
  btn.textContent = 'Reload';
  btn.addEventListener('click', () => location.reload());
  banner.appendChild(text);
  banner.appendChild(btn);
  document.body.appendChild(banner);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden && reloadSafe()) location.reload();
  });
}

// ── Daemon boot identity / "daemon updated — reload" nudge (HS6) ──
//
// The config payload carries the daemon process's boot_id, and every
// config lane lands on the applyGatewayConfig chokepoint (boot fetch,
// tunnel config RPC, reconnect hydration) — plus the handover status
// poll feeds it independently. A tab that hears a DIFFERENT boot_id
// than it first recorded is talking to a NEW daemon process on the same
// origin (a handover successor, or a plain restart after an update):
// state the fact and offer the reload instead of letting the tab lie —
// the same stale-photograph class as the bundle stamp, one level up.
let daemonBootId = '';
let daemonBootNudged = false;
function maybeNudgeDaemonBoot(bootId) {
  const boot = String(bootId || '').trim();
  if (!boot) return;
  if (!daemonBootId) { daemonBootId = boot; return; }
  if (boot === daemonBootId || daemonBootNudged) return;
  daemonBootNudged = true;
  console.info(`[dashboard] daemon boot ${boot} is answering; this tab attached to ${daemonBootId} — reload to reattach`);
  const reloadSafe = () =>
    !(document.getElementById('new-session-input')?.value || '').trim();
  if (document.hidden && reloadSafe()) {
    location.reload();
    return;
  }
  const banner = document.createElement('div');
  banner.id = 'ui-daemon-boot-banner';
  const text = document.createElement('span');
  text.textContent = 'The daemon updated — a new process is serving this dashboard.';
  const btn = document.createElement('button');
  btn.textContent = 'Reload';
  btn.addEventListener('click', () => location.reload());
  banner.appendChild(text);
  banner.appendChild(btn);
  document.body.appendChild(banner);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden && reloadSafe()) location.reload();
  });
}

// ── Per-tab identity ──
//
// A random id minted once per browser tab (sessionStorage is per-tab and
// survives reloads). Sent on both event lanes — `?tab=` on the /ws URL
// and `tab_id` in control-tunnel offers — so the daemon's tab-presence
// surface (`api_dashboard_tabs`, Access pane) can group one tab's
// connections and this tab can recognize itself in the list. Opaque and
// authority-free: the daemon sanitizes it and uses it for display only.
const INTENDANT_TAB_ID = (() => {
  try {
    const stored = sessionStorage.getItem('intendant_tab_id') || '';
    if (/^[A-Za-z0-9_-]{8,64}$/.test(stored)) return stored;
    const minted = (window.crypto && crypto.randomUUID)
      ? crypto.randomUUID()
      : 'tab-' + Math.random().toString(36).slice(2) + Date.now().toString(36);
    sessionStorage.setItem('intendant_tab_id', minted);
    return minted;
  } catch (_) {
    // Private-mode/storage-denied fallback: stable for this page load only.
    return 'tab-' + Math.random().toString(36).slice(2) + Date.now().toString(36);
  }
})();

// QA readback (window.qa convention) + one explicit test hook: the build
// stamp and nudge state are module-scoped, and the mismatch path can only
// be exercised for real by building a second bundle — the hook lets the
// lane-verify harness drive it with a synthetic server stamp instead.
window.qa = Object.assign(window.qa || {}, {
  buildInfo: () => ({ build: INTENDANT_APP_BUILD, nudged: staleBuildNudged }),
  bootInfo: () => ({ bootId: daemonBootId, nudged: daemonBootNudged }),
  tabId: () => INTENDANT_TAB_ID,
  loopbackLaneInfo: () => ({
    staleTokenNudged: loopbackTokenStaleNudged,
    failStreak: ownerLaneApiFailStreak,
  }),
  __testNudgeStaleBuild: (v) => maybeNudgeStaleBuild(v),
  __testNudgeDaemonBoot: (v) => maybeNudgeDaemonBoot(v),
});

// ── Legacy federation auth compatibility ──
//
// When the daemon's `[server.auth] bearer_token` is set, federation
// REST endpoints (/api/peers*, /api/coordinator/*, /api/sessions,
// /api/worktrees) and
// /ws all require the matching token. The dashboard stores the
// operator-supplied token in localStorage when configured by older
// builds or custom tooling and:
//
//   - includes it in `Authorization: Bearer <token>` on federation
//     fetch() calls via `authedFetch()`
//   - appends it as `?token=<token>` on the /ws URL via `buildWsUrl()`,
//     since browser `WebSocket` opens can't natively set headers
//
// When unset (the normal certificate-first path), all paths sail through with no Authorization
// header and no `?token=` query — the daemon's `verify_bearer_*`
// helpers treat None as "no enforcement."
const FEDERATION_TOKEN_KEY = 'intendantFederationBearerToken';

// ── Loopback admission token ──
//
// Every daemon boot mints a per-boot loopback admission token; without
// it, loopback requests no longer reach the trusted-local owner lane
// (tokenless loopback is refused with a named error). Owner surfaces
// hand the token to this page as `?token=` on the opened URL — the
// boot-printed URL, `intendant ctl dashboard-url`, QA rigs — and the
// page stores it per-origin, strips it from the visible URL, and
// attaches it to every same-origin request. mTLS transports ignore the
// extra header (the client certificate authenticates those), so
// attaching unconditionally is safe on every posture. Tokens rotate
// each daemon boot: a stale stored token surfaces the daemon's named
// 401 pointing at `intendant ctl dashboard-url`.
const LOOPBACK_TOKEN_KEY = 'intendantLoopbackToken';

(function captureLoopbackToken() {
  try {
    const params = new URLSearchParams(location.search);
    const token = (params.get('token') || '').trim();
    if (token) {
      localStorage.setItem(LOOPBACK_TOKEN_KEY, token);
      // Strip the secret from the visible/bookmarkable URL.
      params.delete('token');
      const query = params.toString();
      history.replaceState(
        null,
        '',
        location.pathname + (query ? '?' + query : '') + location.hash
      );
    }
  } catch {
    /* storage/history unavailable; the URL keeps carrying the token */
  }
})();

// ── Follow carry (update-abstraction §2.3) ──
//
// A drain auto-follow hops ORIGINS, so the predecessor tab's state
// arrives explicitly: a `&carry=<base64 json>` suffix on the hash
// (fragments never reach the server), holding the route, the open
// session-window set, the two sub-tab choices, the composer draft, the
// pre-swap build stamps for the completion-honesty compare, and — on
// the legacy `[server.auth] bearer_token` posture (R-A4) — the bearer,
// which is per-origin localStorage and would not follow the hop by
// itself. The capture-strip pattern applies verbatim: decode, strip
// from the visible URL, apply. Everything in the blob is data the
// LINKING page could already put in a URL — the same trust class as
// the `?token=` capture above (junk seeds break only this tab's own
// state, loudly).
let pendingFollowCarry = null;

(function captureFollowCarry() {
  try {
    const hash = String(location.hash || '');
    const at = hash.indexOf('&carry=');
    if (at < 0) return;
    const rest = hash.slice(at + '&carry='.length);
    const end = rest.indexOf('&');
    const encoded = end >= 0 ? rest.slice(0, end) : rest;
    const cleanedHash =
      hash.slice(0, at) + (end >= 0 ? rest.slice(end) : '');
    // Strip the blob from the visible/bookmarkable URL before anything
    // else can read it (the router parses location.hash later in this
    // same module pass).
    history.replaceState(
      null,
      '',
      location.pathname + location.search + (cleanedHash === '#' ? '' : cleanedHash)
    );
    if (!encoded || encoded.length > 32768) return;
    const binary = atob(encoded);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    const blob = JSON.parse(new TextDecoder().decode(bytes));
    if (blob && typeof blob === 'object' && blob.v === 1) pendingFollowCarry = blob;
  } catch {
    /* malformed or oversized carry — land with this origin's own state */
  }
})();

function getLoopbackToken() {
  try {
    return localStorage.getItem(LOOPBACK_TOKEN_KEY) || '';
  } catch {
    return '';
  }
}

// ── Owner-lane API outcome watch ──
//
// Static assets are authority-free, so a tab holding a stale per-boot
// admission token still loads while every owner-lane /api call bounces
// off the daemon's NAMED 401 — without a surface the page just looks
// empty. Every /api HTTP call funnels through the wrapped window.fetch
// below (the facade's HTTP adapters, authedFetch, and bare call sites
// alike), so ONE observer there does two honest things:
//   - the named admission-token refusal raises a once-per-page,
//     dismissible banner telling the owner how to reopen the tab;
//   - the first delivered-OK response after a failure streak re-runs
//     the unfueled empty-state probe, which otherwise retires forever
//     after its ~40s boot window (recovery cases: the daemon came up
//     after the probe gave up, or a freshly tokened tab re-seeded this
//     origin's storage and the stale tab's calls started landing).
// The marker below must match the server's refusal copy —
// loopback_token.rs pins both sides.
const LOOPBACK_STALE_TOKEN_MARKER = 'per-boot admission token';
let loopbackTokenStaleNudged = false;
let ownerLaneApiFailStreak = 0;

function maybeShowStaleLoopbackTokenBanner() {
  if (loopbackTokenStaleNudged) return;
  loopbackTokenStaleNudged = true;
  console.warn(
    '[dashboard] the daemon refused this tab\'s loopback admission token '
    + '(tokens rotate every daemon boot) — reopen via `intendant ctl dashboard-url`'
  );
  const banner = document.createElement('div');
  banner.id = 'ui-loopback-token-banner';
  const text = document.createElement('span');
  text.textContent =
    'This tab\'s admission token is stale, so the daemon is refusing its API '
    + 'calls. Reopen the dashboard with ';
  const cmd = document.createElement('code');
  cmd.textContent = 'intendant ctl dashboard-url';
  text.appendChild(cmd);
  text.appendChild(document.createTextNode(' (or from the app).'));
  const btn = document.createElement('button');
  btn.textContent = 'Dismiss';
  btn.addEventListener('click', () => banner.remove());
  banner.appendChild(text);
  banner.appendChild(btn);
  document.body.appendChild(banner);
}

function noteOwnerLaneApiFailure() {
  ownerLaneApiFailStreak += 1;
}

function noteOwnerLaneApiSuccess() {
  if (ownerLaneApiFailStreak === 0) return;
  ownerLaneApiFailStreak = 0;
  // The lane just proved itself after refusals/outages — re-ask the
  // empty-state probe, whose own retries may have long expired.
  refreshUnfueledEmptyState().catch(() => {});
}

// Never alters the caller's promise: observation only. A delivered
// non-401 4xx is a per-route verdict on a WORKING lane — neither a
// failure nor a recovery.
function observeOwnerLaneApiOutcome(fetchPromise) {
  fetchPromise.then(resp => {
    try {
      if (!resp) return;
      if (resp.ok) {
        noteOwnerLaneApiSuccess();
      } else if (resp.status === 401) {
        noteOwnerLaneApiFailure();
        if (!loopbackTokenStaleNudged) {
          resp.clone().json().then(body => {
            if (String(body?.error || '').includes(LOOPBACK_STALE_TOKEN_MARKER)) {
              maybeShowStaleLoopbackTokenBanner();
            }
          }).catch(() => {});
        }
      } else if (resp.status >= 500) {
        noteOwnerLaneApiFailure();
      }
    } catch {
      /* observation is best-effort */
    }
  }, () => {
    noteOwnerLaneApiFailure();
  });
}

// Attach the loopback token to every same-origin request. Cross-cutting
// by design — the token is transport admission, not per-call auth — and
// deliberately installed BEFORE the hosted-control (31b), multihost
// (49), and files-IDE (55) fetch wrappers so they chain through it.
(function attachLoopbackTokenToFetch() {
  const bareFetch = window.fetch.bind(window);
  window.fetch = (input, init) => {
    try {
      const token = getLoopbackToken();
      if (token) {
        const url =
          typeof input === 'string' ? input : (input && input.url) || '';
        const sameOrigin =
          url.startsWith('/') || url.startsWith(location.origin);
        if (sameOrigin) {
          const baseHeaders =
            (init && init.headers) ||
            (typeof input !== 'string' && input && input.headers) ||
            {};
          const headers = new Headers(baseHeaders);
          if (!headers.has('x-intendant-loopback-token')) {
            headers.set('x-intendant-loopback-token', token);
          }
          init = { ...(init || {}), headers };
        }
      }
    } catch {
      /* malformed input — fall through to the bare call untouched */
    }
    const result = bareFetch(input, init);
    try {
      const url =
        typeof input === 'string' ? input : (input && input.url) || '';
      const path = url.startsWith(location.origin)
        ? url.slice(location.origin.length)
        : url;
      // Same-origin owner-lane calls only: a fleet daemon's absolute
      // origin never matches, so ITS refusals cannot raise THIS tab's
      // banner or count against this lane's streak.
      if (path.startsWith('/api/')) observeOwnerLaneApiOutcome(result);
    } catch {
      /* observation is best-effort; the caller's promise is untouched */
    }
    return result;
  };
})();

// ── Same-home sibling loopback-token handoff ──
//
// Sibling daemons on THIS home refuse tokenless loopback like every
// daemon, and this page holds only its own daemon's token (per-origin
// storage). Opening a loopback sibling therefore asks the reached
// daemon for its same-home instance map (/api/local-daemons/tokens —
// owner-posture only; served per-request, never persisted) and opens
// the sibling's own tokened URL so its page seeds its own origin.
// Non-loopback and mTLS targets pass through untouched. Cached per
// page load, but the cache is a resilience floor, not the read of
// record (R-A2): a port the cached map does not name triggers ONE
// re-fetch — a successor that booted after the cache filled (the
// doorway-click and follow-watch window) is found by the fresh map,
// and only a genuinely unknown port degrades to the bare URL and the
// sibling's named 401 guidance. Shared: the Access fleet links
// (43-access-panes), the handover doorways, and the drain follow
// watch (ui2-handover) all route through these helpers.
let accessSiblingTokenMapPromise = null;

function siblingLoopbackTokenMap(fresh) {
  if (fresh || !accessSiblingTokenMapPromise) {
    accessSiblingTokenMapPromise = fetch('/api/local-daemons/tokens')
      .then(resp => (resp.ok ? resp.json() : { instances: [] }))
      .catch(() => ({ instances: [] }));
  }
  return accessSiblingTokenMapPromise;
}

// The one token read: cached map first, ONE re-fetch on a miss (the
// map served by a draining daemon keeps naming newcomers until it
// exits). '' when the port stays unknown.
async function siblingTokenForPort(port) {
  const wanted = String(port || '');
  if (!wanted) return '';
  const lookup = map =>
    ((map && map.instances) || []).find(inst => String(inst.port) === wanted);
  let entry = lookup(await siblingLoopbackTokenMap(false));
  if (!entry || !entry.token) {
    entry = lookup(await siblingLoopbackTokenMap(true));
  }
  return (entry && entry.token) || '';
}

async function withSiblingLoopbackToken(rawUrl) {
  try {
    const url = new URL(rawUrl, location.href);
    const host = url.hostname.replace(/^\[|\]$/g, '').toLowerCase();
    const loopback =
      host === 'localhost' || host === '::1' || /^127(?:\.\d{1,3}){3}$/.test(host);
    if (!loopback || url.searchParams.has('token')) return rawUrl;
    const port = url.port || (url.protocol === 'https:' ? '443' : '80');
    const token = await siblingTokenForPort(port);
    if (!token) return rawUrl;
    url.searchParams.set('token', token);
    return url.toString();
  } catch {
    return rawUrl;
  }
}

function getFederationToken() {
  try {
    return localStorage.getItem(FEDERATION_TOKEN_KEY) || '';
  } catch {
    return '';
  }
}

function setFederationToken(token) {
  try {
    if (token && token.trim()) {
      localStorage.setItem(FEDERATION_TOKEN_KEY, token.trim());
    } else {
      localStorage.removeItem(FEDERATION_TOKEN_KEY);
    }
  } catch {
    /* localStorage unavailable (private mode etc.); silently degrade */
  }
}

// Fetch wrapper that adds `Authorization: Bearer <token>` when a
// federation token is configured. Use for federation REST endpoints;
// discovery (/.well-known/...) and dashboard bootstrap (/config) use
// plain `fetch` since they're intentionally exempt from auth.
async function authedFetch(url, opts) {
  opts = opts || {};
  const token = getFederationToken();
  if (token) {
    opts = {
      ...opts,
      headers: { ...(opts.headers || {}), Authorization: `Bearer ${token}` },
    };
  }
  return fetch(url, opts);
}

// When running in the macOS app bundle, the page is served from a custom
// scheme (intendant://) for secure-context access to getUserMedia. WebSocket
// connections bypass the scheme handler and need the real backend address.
//
// Token: appends `?token=<token>` when a federation token is stored,
// so the daemon's `verify_bearer_for_ws` accepts the upgrade. Daemon-
// to-daemon connections (IntendantWsTransport) use the Authorization
// header instead; the server checks both.
function buildWsUrl(path) {
  let url;
  if (window.__intendantPort) {
    const scheme = window.__intendantBackendTls ? 'wss://' : 'ws://';
    url = scheme + '127.0.0.1:' + window.__intendantPort + (path || '');
  } else {
    const p = location.protocol === 'https:' ? 'wss:' : 'ws:';
    url = p + '//' + location.host + (path || '');
  }
  // Federation bearer when configured, else the loopback admission
  // token — the daemon's verify_bearer_for_ws accepts either, and the
  // loopback gate reads the same `?token=`.
  const token = getFederationToken() || getLoopbackToken();
  if (token) {
    const sep = url.includes('?') ? '&' : '?';
    url += sep + 'token=' + encodeURIComponent(token);
  }
  // Tab presence: browsers can't set headers on WebSocket opens, so the
  // per-tab id rides the URL the same way the token does.
  url += (url.includes('?') ? '&' : '?') + 'tab=' + encodeURIComponent(INTENDANT_TAB_ID);
  return url;
}

// ── Constants (rendering only — all logic in WASM) ──
const LEVEL_ICONS = {
  info: '\u2139', model: '\u2726', agent: '\u25B6', error: '\u2716', warn: '\u26A0',
  subagent: '\u2726', detail: '\u00B7', debug: '\u2022', presence: '\u25C9',
};
const LEVEL_TOOLTIPS = {
  info: 'Info', model: 'Model', agent: 'Agent', error: 'Error', warn: 'Warning',
  subagent: 'Sub-agent', detail: 'Detail', debug: 'Debug', presence: 'Presence',
};

// ── Minimal JS state (rendering only) ──
let app = null;
let activeTab = 'activity';
let autoScroll = true;
// Deep links (#settings, …) run switchTab during script evaluation, which
// reads these once-per-page flags — declare them before that call, not
// next to their loaders further down (TDZ).
let settingsLoaded = false;
let apiKeyStatusLoaded = false;
// Deep-linking #sessions (and #sessions/worktrees) runs loadSessions /
// loadWorktrees synchronously on that same script-evaluation path — all
// sessions/worktrees module state they touch must be declared up here,
// not next to their renderers (TDZ).
const SESSION_LIST_RECENT_LIMIT = 600;
// Sessions render in viewport-sized pages: the initial window, the
// IntersectionObserver auto-append step, and the Show-more fallback step
// are all one page. Small pages keep the tab's DOM budget flat no matter
// how large the corpus grows.
const SESSION_CARD_RENDER_PAGE = 60;
const WORKTREE_CARD_RENDER_LIMIT = 200;
// Show-more render windows: how many cards the list renderers paint before
// offering a "Show N more" button (sessions also auto-grow via a scroll
// sentinel). Reset on filter/search/sort changes and on a fresh (uncached)
// list load.
let sessionsRenderWindow = SESSION_CARD_RENDER_PAGE;
let worktreesRenderWindow = WORKTREE_CARD_RENDER_LIMIT;
let _sessionsLoadToken = 0;
let _sessionsStreamAbort = null;
let _sessionDeepSearchToken = 0;
let _sessionDeepSearchAbort = null;
let _sessionDeepSearch = {
  query: '',
  mode: 'all_keywords',
  sourceFilter: 'all',
  active: false,
  loading: false,
  waiting: false,
  loaded: false,
  error: null,
  projectFilter: [],
  searched: 0,
  truncated: false,
  limit: 0,
  truncatedFiles: 0,
  results: new Map(),
};
// Quick-search message lane (default on; ?message_search=off escape): state of
// the last /api/sessions/message-search request, unioned into the Recent
// list under the metadata lane. Declared up here with the other sessions
// module state (deep-link TDZ, above); the lane's code lives in
// 57-sessions-message-search.js and the render touchpoints in
// 57-sessions-replay.js.
let _msgSearchFlagMemo = null;
let _sessionMsgSearchToken = 0;
let _sessionMsgSearchAbort = null;
let _sessionMsgSearchTimer = null;
let _sessionMsgSearch = {
  sig: '',            // request signature the current state answers
  query: '',          // raw query text of that request
  queryLower: '',     // lowercased twin (the metadata lane compares lowercased)
  active: false,      // results applied and live
  loading: false,     // request in flight (or scheduled retry)
  state: '',          // server coverage state: ready | building | partial
  partialReason: null,
  error: '',
  unavailable: '',    // non-empty: honest "cannot serve here" note
  hits: new Map(),    // `${source}:${session_id}` → response session entry
  extrasHint: 0,      // apply-time count of hits with no row in _cachedSessions
                      // (status-line hint; render-side stubs re-derive
                      // membership per pass from `hits`)
  moreAvailable: false, // server returned a cursor (further pages exist)
  windowDays: 0,
  seq: 0,             // bumps on every visible change; render keys include it
};
let _sessionsHydrationHideTimer = null;
let _sessionsHydrationState = {
  active: false,
  done: false,
  error: '',
  phase: 'idle',
  received: 0,
  limit: SESSION_LIST_RECENT_LIMIT,
};
let _sessionsRenderTimer = null;
let _sessionsRenderLastTs = 0;
const SESSIONS_RENDER_MIN_INTERVAL_MS = 250;
// Sessions list render-pass state (see 57-sessions-replay.js): the
// #sessions deep link runs loadSessions → resetSessionsListRenderState on
// this same script-evaluation path.
const _sessionsListRenderState = new Map(); // list element id → pass state
let _sessionCardBuildSeq = 0; // stamps built cards; QA asserts node identity by it
let worktreesRequestSerial = 0;
let worktreesActivityClearTimeout = null;
let worktreesLoadPromise = null;
const pendingWorktreeRemovals = new Set();
const worktreeRemovalQueue = [];
let activeWorktreeRemovalPath = '';
// #sessions/new runs updateNewSessionProjectPrefills → the project-status
// debounce on the same eval path.
let newSessionProjectStatusTimer = null;
let newSessionProjectObservedValue = null;

// ── Hidden-pane render deferral ──
// High-frequency events (transport ticks, update_usage, session refreshes)
// used to rebuild large DOM regions in panes the user wasn't looking at.
// Renderers route through renderOrDefer(tab, key, fn): visible panes render
// immediately; hidden panes remember only the LATEST render thunk per key
// and run it once when the pane is next shown (switchTab / tab visibility).
const paneDeferredRenders = new Map();
function paneIsVisible(tab) {
  return activeTab === tab && !document.hidden;
}
function renderOrDefer(tab, key, fn) {
  if (paneIsVisible(tab)) {
    paneDeferredRenders.get(tab)?.delete(key);
    fn();
    return;
  }
  let pending = paneDeferredRenders.get(tab);
  if (!pending) {
    pending = new Map();
    paneDeferredRenders.set(tab, pending);
  }
  pending.set(key, fn);
}
function flushPaneRenders(tab) {
  const pending = paneDeferredRenders.get(tab);
  if (!pending || !pending.size) return;
  paneDeferredRenders.delete(tab);
  for (const fn of pending.values()) {
    try { fn(); } catch (err) { console.warn('[dashboard] deferred render failed', err); }
  }
}
document.addEventListener('visibilitychange', () => {
  if (!document.hidden) flushPaneRenders(activeTab);
});
// Diagnostic handle for QA harnesses (the app script is module-scoped, so
// probes can't reach these bindings by name).
window.__intendantPaneDiag = {
  activeTab: () => activeTab,
  deferredCounts: () => {
    const out = {};
    for (const [tab, pending] of paneDeferredRenders) out[tab] = pending.size;
    return out;
  },
  // QA hooks for the log scroll behavior (real append pipeline).
  logAppendTest: (n = 50, text = 'synthetic log entry') => {
    for (let i = 0; i < n; i++) {
      renderLogEntry({ level: 'info', source: 'debug', content: `${text} ${i}` });
    }
  },
  logMetrics: () => {
    const s = document.getElementById('log-stream');
    return {
      scrollTop: s ? s.scrollTop : -1,
      scrollHeight: s ? s.scrollHeight : -1,
      clientHeight: s ? s.clientHeight : -1,
      autoScroll,
      logEntryCount,
      newBelow: logNewBelowCount,
    };
  },
};

// While the reader is scrolled up in the live log, arriving entries never
// move the view; they are counted on the jump-to-live button instead.
let logNewBelowCount = 0;
function noteMainLogNewBelow(count = 1) {
  if (autoScroll || concurrentLogDetachedFragment) return;
  logNewBelowCount += count;
  const btn = document.getElementById('scroll-bottom');
  if (!btn) return;
  btn.classList.add('visible');
  btn.textContent = (logNewBelowCount > 99 ? '99+' : String(logNewBelowCount)) + ' ↓';
  btn.title = `${logNewBelowCount} new ${logNewBelowCount === 1 ? 'entry' : 'entries'} below — jump to live`;
}
function resetMainLogNewBelow() {
  logNewBelowCount = 0;
  const btn = document.getElementById('scroll-bottom');
  if (!btn) return;
  btn.textContent = '↓';
  btn.title = 'Scroll to bottom';
}

let logEntryCount = 0;
// Idle empty state for the live log: visible only while the stream has
// zero entries. Called wherever logEntryCount changes to/from zero.
function updateLogEmptyState() {
  const empty = document.getElementById('log-empty-state');
  if (empty) empty.classList.toggle('hidden', logEntryCount > 0);
}

/* First-run fueling nudge: when the daemon holds no provider credential,
   the Activity empty state says so and points at the fix instead of
   inviting a task that would only fail. Re-checked whenever the vault
   lease state refreshes, so it clears the moment fuel lands. */
const LOG_EMPTY_DEFAULT_TITLE = 'No activity yet';
const LOG_EMPTY_DEFAULT_HINT = 'Send a task below to start the agent, or pick a session from Sessions.';

/* External-agent availability: which backends this
   daemon can actually spawn. External agents run on their own accounts,
   so while one is signed in or leased the fueling nudge leads with a
   "ready to work" headline instead of a blocker — and the new-session
   picker greys out backends whose CLI is missing so a doomed spawn is
   visible before Start. */
let externalAgentAvailability = null; // null = not yet known
let externalAgentAvailabilityFetch = null;
/* One applier for every source of fresh rows — the fetch below AND the
   daemon's `external_agents_changed` broadcast (an install/uninstall
   observed by a re-probe) — so the picker and the Settings sign-in cards
   repaint together wherever the update came from. */
function applyExternalAgentAvailability(list) {
  if (!Array.isArray(list)) return;
  externalAgentAvailability = list;
  applyExternalAgentAvailabilityToNewSessionPicker();
  // The Settings sign-in pre-flight (32-vault-custody.js) reads the same
  // store; repaint its cards so a freshly detected CLI unmutes without
  // a tab re-entry. Renders are focus-guarded and cheap.
  if (typeof renderAgentSigninSection === 'function') renderAgentSigninSection();
  // The daemon-served model catalogs ride the same rows (card
  // 01KZR0QP9A): repaint every kimi model picker so a catalog learned
  // mid-run (first Kimi spawn, config change) lands without a reload.
  // Each populate preserves a still-valid current selection.
  if (typeof populateNewSessionKimiModelSelect === 'function') {
    populateNewSessionKimiModelSelect();
  }
  if (typeof refreshSettingsKimiModelOptions === 'function') {
    refreshSettingsKimiModelOptions();
  }
  if (typeof stationScheduleUpdate === 'function') stationScheduleUpdate();
}

/* ── Per-backend model catalogs (card 01KZR0QP9A) ──
   THE one SPA source for backend model vocabularies, derived from the
   daemon-served availability rows above (`row.models`, learned from live
   backend runs). Nothing here is ever fabricated: an unknown catalog
   renders an honest empty state and every picker keeps its free-text
   custom entry. The four historic hardcoded kimi model mirrors (session
   launch, settings, agenda start sheet, Station controls) all derive
   from here now — a daemon-side needle test pins the mirrors dead. */
function backendModelCatalog(backendId) {
  const rows = Array.isArray(externalAgentAvailability) ? externalAgentAvailability : null;
  const row = rows ? rows.find(agent => agent && agent.id === backendId) : null;
  const list = row && row.models && Array.isArray(row.models.list) ? row.models.list : null;
  const models = list ? list.filter(m => m && typeof m.id === 'string' && m.id.trim()) : [];
  /* Compiled-baseline suggestions (card 01KZR67RHT): the daemon-vendored
     public-lineup entries the learned catalog does not already contain,
     served in `compiled_suggestions` — never inside `models`, so compiled
     entries never masquerade as observed. The daemon already subtracts
     learned ids; the re-filter here keeps the never-both invariant even
     against a stale cached body. */
  const learnedIds = new Set(models.map(m => m.id));
  const suggestions = row && Array.isArray(row.compiled_suggestions)
    ? row.compiled_suggestions.filter(m =>
        m && typeof m.id === 'string' && m.id.trim() && !learnedIds.has(m.id))
    : [];
  if (!list) {
    return {
      known: false,
      models: [],
      suggestions,
      reason: row
        ? (String(row.models_reason || '') ||
           (row.installed === false ? 'not-installed' : 'no-run-observed'))
        : 'unknown',
    };
  }
  return { known: true, models, suggestions, reason: null };
}

/* True when a model id is offered by the picker vocabulary — the learned
   catalog OR the compiled suggestions. Callers mapping a pinned model onto
   select-vs-Custom-row use this so a suggested pin selects its own option
   instead of duplicating into the Custom row. */
function kimiCatalogOffers(catalog, id) {
  return catalog.models.some(m => m.id === id)
    || catalog.suggestions.some(m => m.id === id);
}

/* Honest one-liner for a kimi picker's current catalog state ('' when a
   non-empty catalog is known). With compiled suggestions present the copy
   says they exist but are unverified — a refused pick falls back to Kimi's
   default (the daemon's degrade-once), never a dead session. */
function kimiModelCatalogNote(catalog) {
  const suggested = catalog.suggestions.length > 0;
  if (catalog.known) {
    if (catalog.models.length) return '';
    return suggested
      ? 'Kimi reports no configured models — suggested models are unverified; a refused pick falls back to Kimi’s default.'
      : 'Kimi reports no configured models — use the default or a custom id.';
  }
  if (catalog.reason === 'not-installed') {
    return suggested
      ? 'Suggested models are unverified until Kimi Code is installed and a session runs.'
      : 'Model list appears after Kimi Code is installed and a session runs.';
  }
  return suggested
    ? 'Suggested models are unverified until the first Kimi Code run; a refused pick falls back to Kimi’s default.'
    : 'Model list unavailable until the first Kimi Code run — use a custom id for a pin.';
}

/* Rebuild one kimi model <select> from the daemon-served catalog:
   inherit option, catalog entries, an inline disabled note when the
   catalog is unknown/empty, and the Custom escape hatch. Preserves the
   current selection when it is still offered; returns the catalog so
   callers can map a pinned model onto their own custom-input rows. */
function populateKimiModelSelect(select, { inheritValue = '', inheritLabel = 'Default' } = {}) {
  const catalog = backendModelCatalog('kimi');
  if (!select) return catalog;
  const previous = select.value || inheritValue;
  select.replaceChildren();
  const inherit = document.createElement('option');
  inherit.value = inheritValue;
  inherit.textContent = inheritLabel;
  select.appendChild(inherit);
  const modelOption = (model) => {
    const option = document.createElement('option');
    option.value = model.id;
    const label = typeof model.display_name === 'string' ? model.display_name.trim() : '';
    option.textContent = label && label !== model.id ? `${label} — ${model.id}` : model.id;
    return option;
  };
  for (const model of catalog.models) {
    select.appendChild(modelOption(model));
  }
  if (catalog.suggestions.length) {
    /* Compiled-baseline entries render as their own clearly-labeled group
       (card 01KZR67RHT) — real fresh-install choices, visually apart from
       the learned catalog above. */
    const group = document.createElement('optgroup');
    group.label = 'Suggested models';
    for (const model of catalog.suggestions) {
      group.appendChild(modelOption(model));
    }
    select.appendChild(group);
  }
  const note = kimiModelCatalogNote(catalog);
  if (note) {
    const hint = document.createElement('option');
    hint.disabled = true;
    hint.value = '__catalog_note__';
    hint.textContent = `— ${note} —`;
    select.appendChild(hint);
  }
  const custom = document.createElement('option');
  custom.value = '__custom__';
  custom.textContent = 'Custom model id…';
  select.appendChild(custom);
  select.title = note;
  select.value =
    previous === '__custom__' ||
    previous === inheritValue ||
    kimiCatalogOffers(catalog, previous)
      ? previous
      : inheritValue;
  return catalog;
}
let externalAgentAvailabilitySeq = 0;
function refreshExternalAgentAvailability(options = {}) {
  const refresh = options.refresh === true;
  // An explicit re-probe (picker open, Agent accounts open) must not be
  // swallowed by a plain fetch already in flight — the daemon coalesces
  // via its bounded-TTL cache, so a second request is cheap and exact.
  if (!externalAgentAvailabilityFetch || refresh) {
    // Last writer wins: when a forced re-probe overtakes an in-flight
    // plain fetch, the slower (possibly cache-served) response must not
    // overwrite the fresher rows — only the newest request applies.
    const seq = ++externalAgentAvailabilitySeq;
    externalAgentAvailabilityFetch = fetchExternalAgentAvailability({ refresh })
      .then(body => {
        if (seq === externalAgentAvailabilitySeq) {
          applyExternalAgentAvailability(body?.external_agents);
        }
        return externalAgentAvailability;
      })
      .catch(() => null)
      .finally(() => {
        if (seq === externalAgentAvailabilitySeq) externalAgentAvailabilityFetch = null;
      });
  }
  return externalAgentAvailabilityFetch;
}
function installedExternalAgents() {
  return Array.isArray(externalAgentAvailability)
    ? externalAgentAvailability.filter(agent => agent && agent.installed)
    : [];
}
function readyExternalAgents() {
  // "Ready" = usable with no further credential step: fueled by a
  // subscription lease, or signed in on the daemon with its own account.
  // A signed-in backend whose onboarding never finished (login_incomplete
  // — kimi's credential-without-providers state) is NOT ready: its
  // sessions die at the first prompt until setup is finished.
  return installedExternalAgents().filter(
    agent => agent.leased || (agent.local_login === true && agent.login_incomplete !== true)
  );
}
function applyExternalAgentAvailabilityToNewSessionPicker() {
  const select = document.getElementById('new-session-agent');
  if (!select || !Array.isArray(externalAgentAvailability)) return;
  for (const agent of externalAgentAvailability) {
    const option = select.querySelector(`option[value="${agent.id}"]`);
    if (!option) continue;
    const missing = agent.installed === false;
    option.disabled = missing;
    // The PATH-inheritance hint outranks the generic not-found copy: it
    // names where the CLI actually is and why the daemon can't see it
    // (installed mid-run into a directory the daemon's boot-time PATH
    // lacks — restart to pick it up).
    option.title = missing
      ? (agent.path_hint || `${agent.command || agent.id} was not found on the daemon host`)
      : '';
  }
  // A backend restored from last-used prefs (or picked before this probe
  // landed) may just have been greyed out — fall back to the inherit
  // default instead of leaving a doomed launch selected. The re-render
  // sees the reset value, so this cannot recurse.
  const selected = select.options[select.selectedIndex];
  if (selected && selected.disabled) {
    select.value = '';
    renderNewSessionAgentControls();
  }
}

let unfueledCheckPromise = null;
function refreshUnfueledEmptyState() {
  // Concurrent callers share the in-flight check's REAL verdict. (This
  // used to answer a fabricated `true` — "known" — while another check
  // was in flight; when a vault-lease refresh overlapped one of the boot
  // probe's attempts, scheduleUnfueledProbe read that lie as "answered"
  // and retired its retry chain, leaving an unfueled daemon's Activity
  // empty state permanently bare on slow first boots.)
  if (unfueledCheckPromise) return unfueledCheckPromise;
  unfueledCheckPromise = (async () => {
    try {
      // Freshest first: an active lease means fueled, and the lease list
      // updates live as the vault grants/revokes (credentials.manage).
      if (vaultLeaseState.supported === true && vaultLeaseState.leases.length > 0) {
        applyUnfueledEmptyState(false);
        return true;
      }
      // The status frame carries an aggregate `fueled` flag readable by
      // every authorized binding; per-provider api_key_status needs
      // settings.manage. Hosted Connect has no daemon-control binding in the
      // default build.
      const statusFueled = dashboardControlTransport?.lastStatus?.fueled;
      if (typeof statusFueled === 'boolean') {
        if (!statusFueled) await refreshExternalAgentAvailability();
        applyUnfueledEmptyState(!statusFueled);
        return true;
      }
      const keys = await fetchApiKeyStatus();
      if (!keys || typeof keys !== 'object') return false;
      const unfueled = !(keys.openai || keys.anthropic || keys.gemini);
      if (unfueled) await refreshExternalAgentAvailability();
      applyUnfueledEmptyState(unfueled);
      return true;
    } catch {
      // Unknown (transport not up yet, or a daemon predating the flag):
      // keep the default copy rather than guessing.
      return false;
    } finally {
      unfueledCheckPromise = null;
    }
  })();
  return unfueledCheckPromise;
}
function applyUnfueledEmptyState(unfueled) {
  const empty = document.getElementById('log-empty-state');
  const title = empty?.querySelector('.ui-empty-title');
  const hint = empty?.querySelector('.ui-empty-hint');
  if (!empty || !title || !hint) return;
  if (!unfueled) {
    if (empty.dataset.unfueled) {
      delete empty.dataset.unfueled;
      title.textContent = LOG_EMPTY_DEFAULT_TITLE;
      hint.textContent = LOG_EMPTY_DEFAULT_HINT;
      document.getElementById('log-empty-actions')?.remove();
      document.getElementById('log-empty-external-agents')?.remove();
      document.getElementById('log-empty-install')?.remove();
    }
    return;
  }
  empty.dataset.unfueled = 'true';
  const ready = readyExternalAgents();
  const leadWithReady = !DASHBOARD_CONNECT_MODE && ready.length > 0;
  if (DASHBOARD_CONNECT_MODE) {
    // Scope the claim to the built-in agent: an unfueled daemon still runs
    // external agents (their accounts), terminal, files, and display.
    title.textContent = 'The built-in agent has no fuel yet';
    hint.textContent = 'This daemon is claimed and connected, but holds no provider '
      + 'credential for the built-in agent. Grant a time-boxed lease from your vault '
      + 'and it can start working.';
  } else if (leadWithReady) {
    // Signed-in / leased external agents mean this machine can work right
    // now — lead with that, and demote the built-in agent's missing key to
    // the explanatory line. The greeting must never read as a blocker
    // while the daemon is usable.
    const names = ready.map(agent => agent.label || agent.id);
    const one = names.length === 1;
    title.textContent = `${joinAgentNames(names)} ${one ? 'is' : 'are'} ready to work`;
    hint.textContent = (one
      ? 'It runs on its own account and needs no fuel — send it a task below. '
      : 'They run on their own accounts and need no fuel — pick one as the target below and send a task. ')
      + 'The built-in agent has no fuel yet: add a provider key in Settings → API Keys '
      + '(applies immediately, no restart), or use a .env key on the daemon or a vault credential lease.';
  } else {
    // Scope the claim to the built-in agent: an unfueled daemon still runs
    // external agents (their accounts), terminal, files, and display.
    title.textContent = 'The built-in agent has no fuel yet';
    hint.textContent = 'The daemon found no provider API key for the built-in agent. '
      + 'Add a provider key in Settings → API Keys — it applies immediately, '
      + 'no restart. (A .env key on the daemon or a vault credential lease works too.)';
  }
  ensureUnfueledActions(hint);
  applyUnfueledExternalAgentNote(empty, { omitReady: leadWithReady });
}

/* The unfueled CTAs, as peers: add a provider API key, or sign an external
   agent into its subscription account (the Settings “Agent accounts”
   section). Per page load the row's content is constant — connect mode
   never changes mid-load, and both direct variants share the same two
   buttons — so it is built once and removed when fuel lands. */
function ensureUnfueledActions(hint) {
  if (document.getElementById('log-empty-actions')) return;
  const row = document.createElement('div');
  row.id = 'log-empty-actions';
  row.className = 'ui-empty-actions';
  const makeButton = (id, label, onClick) => {
    const btn = document.createElement('button');
    btn.id = id;
    btn.className = 'ui-empty-btn';
    btn.textContent = label;
    btn.addEventListener('click', onClick);
    return btn;
  };
  if (DASHBOARD_CONNECT_MODE) {
    row.appendChild(makeButton('log-empty-fuel', 'Fuel from your vault',
      () => routeTo('access', 'advanced')));
  } else {
    row.appendChild(makeButton('log-empty-fuel', 'Add API keys', () => {
      if (typeof focusSettingsApiKeys === 'function') focusSettingsApiKeys();
      else routeTo('settings');
    }));
    row.appendChild(makeButton('log-empty-signin', 'Sign in an agent', () => {
      if (typeof focusSettingsAgentSignin === 'function') focusSettingsAgentSignin();
      else routeTo('settings', 'accounts');
    }));
  }
  hint.insertAdjacentElement('afterend', row);
}

/* "A and B" / "A, B, and C" over agent display names. */
function joinAgentNames(names) {
  if (names.length <= 2) return names.join(' and ');
  return `${names.slice(0, -1).join(', ')}, and ${names[names.length - 1]}`;
}

/* The nudge's counterweight: name the external agents that still work, by
   actual auth posture — one sentence per posture class, never one per
   agent. A leased or locally-signed-in backend needs no fuel; a signed-out
   one needs its own login or an oauth lease from the vault. `omitReady`
   drops the two no-fuel classes when the headline already leads with those
   agents. Only rendered while the unfueled state is showing. */
function applyUnfueledExternalAgentNote(empty, { omitReady = false } = {}) {
  const installed = installedExternalAgents();
  const names = agents => joinAgentNames(agents.map(agent => agent.label || agent.id));
  const leased = installed.filter(agent => agent.leased);
  const signedIn = installed.filter(
    agent => !agent.leased && agent.local_login === true && agent.login_incomplete !== true
  );
  const incomplete = installed.filter(
    agent => !agent.leased && agent.local_login === true && agent.login_incomplete === true
  );
  // Antigravity authenticates on the daemon. No Vault OAuth lease or
  // dashboard sign-in ceremony is available for it.
  const needsAgyLogin = installed.some(agent => agent.id === 'agy' && agent.local_login !== true);
  const signedOut = installed.filter(
    agent => agent.id !== 'agy' && !agent.leased && agent.local_login === false
  );
  const ownLogin = installed.filter(
    agent => agent.id !== 'agy' && !agent.leased && agent.local_login !== true && agent.local_login !== false
  );
  const parts = [];
  if (!omitReady && leased.length) {
    parts.push(leased.length === 1
      ? `${names(leased)} is fueled with a subscription lease and ready`
      : `${names(leased)} are fueled with subscription leases and ready`);
  }
  if (!omitReady && signedIn.length) {
    parts.push(signedIn.length === 1
      ? `${names(signedIn)} is signed in on the daemon and needs no fuel`
      : `${names(signedIn)} are signed in on the daemon and need no fuel`);
  }
  if (incomplete.length) {
    // Signed in but unonboarded (kimi's credential-without-providers
    // state): sessions die at their first prompt until setup finishes.
    parts.push(incomplete.length === 1
      ? `${names(incomplete)} is signed in but its setup never finished — use Finish setup on its Vault card`
      : `${names(incomplete)} are signed in but their setup never finished — use Finish setup on their Vault cards`);
  }
  if (signedOut.length) {
    parts.push(signedOut.length === 1
      ? `${names(signedOut)} is installed but signed out — sign it in on the daemon, or lease its subscription from your vault`
      : `${names(signedOut)} are installed but signed out — sign them in on the daemon, or lease their subscriptions from your vault`);
  }
  if (ownLogin.length) {
    parts.push(ownLogin.length === 1
      ? `${names(ownLogin)} is installed and runs on its own login — or a subscription lease from your vault`
      : `${names(ownLogin)} are installed and run on their own logins — or a subscription lease from your vault`);
  }
  if (needsAgyLogin) {
    parts.push('Antigravity uses its own login. Run agy on the daemon host to sign in');
  }
  let note = document.getElementById('log-empty-external-agents');
  if (!parts.length) {
    if (note) note.remove();
  } else {
    if (!note) {
      note = document.createElement('div');
      note.id = 'log-empty-external-agents';
      note.className = 'ui-empty-hint';
      empty.appendChild(note);
    }
    note.textContent = parts.join('. ') + '.';
  }
  applyUnfueledInstallActions(empty);
}

/* Per-backend Install buttons for the unfueled empty state: backends the
   daemon reports NOT installed, where its install-command matrix has a
   lane for this platform (`install.available`). Clicking only PROPOSES —
   the daemon raises the approval showing the exact command — then focuses
   the backend's Vault card, where the install's honest state lives. */
function applyUnfueledInstallActions(empty) {
  const missing = Array.isArray(externalAgentAvailability)
    ? externalAgentAvailability.filter(
        agent => agent && agent.installed === false
          && agent.install && agent.install.available === true && agent.install.command
      )
    : [];
  let row = document.getElementById('log-empty-install');
  if (!missing.length) {
    if (row) row.remove();
    return;
  }
  if (row) row.remove();
  row = document.createElement('div');
  row.id = 'log-empty-install';
  row.className = 'ui-empty-actions';
  const lead = document.createElement('div');
  lead.className = 'ui-empty-hint';
  lead.textContent = (missing.length === 1
    ? `${missing[0].label || missing[0].id} is not installed on this machine — Intendant can run its official installer here, with your approval first.`
    : `${joinAgentNames(missing.map(agent => agent.label || agent.id))} are not installed on this machine — Intendant can run their official installers here, with your approval first.`);
  row.appendChild(lead);
  for (const agent of missing) {
    const btn = document.createElement('button');
    btn.className = 'ui-empty-btn';
    btn.textContent = `Install ${agent.label || agent.id}`;
    btn.title = agent.install.command;
    btn.addEventListener('click', async () => {
      try {
        await daemonApi.request('api_external_agent_install', { backend: agent.id });
      } catch (err) {
        console.warn('install proposal failed', agent.id, err);
      }
      // Refresh lane: adopt the just-proposed install state exactly, not
      // the bounded-TTL cache's up-to-30s-stale rows.
      await refreshExternalAgentAvailability({ refresh: true });
      if (typeof focusSettingsAgentSignin === 'function') focusSettingsAgentSignin(agent.id);
      if (typeof agentInstallEnsurePoll === 'function') agentInstallEnsurePoll();
    });
    row.appendChild(btn);
  }
  empty.appendChild(row);
}
// Probe once the transport can answer; in connect mode the data channel
// (possibly via TURN) can take a while, so keep retrying for ~40s rather
// than racing it. First tick is deferred past script evaluation — the
// probe reads lexical bindings (vaultLeaseState, the transport) that are
// declared further down this script.
function scheduleUnfueledProbe(attempt = 0) {
  refreshUnfueledEmptyState().then(known => {
    if (!known && attempt < 20) setTimeout(() => scheduleUnfueledProbe(attempt + 1), 2000);
  });
}
setTimeout(scheduleUnfueledProbe, 0);
let commandOutputGroupSeq = 0;
const activeCommandOutputGroups = new Map();
const commandOutputGroups = new Map();
const commandOutputGroupByEntry = new WeakMap();
const logEntryCopyTextByEntry = new WeakMap();
const wiredLogCopyButtons = new WeakSet();
let currentPhase = 'idle';
let daemonSessionFullId = '';
let currentSessionFullId = '';
let foregroundSessionFullId = '';
let maximizedSessionWindowId = '';
const sessionWindows = new Map();
const recentSessionStatusPhases = new Map();
const sessionRelationships = new Map();
const sessionRelationshipHydrationInFlight = new Set();
// Relationship-hydration termination (2026-07-05 CPU-storm incident):
// every session ID that has EVER appeared in a served row (any list,
// stream, or poll path) — hydration treats these as resolved without
// touching `_cachedSessions`, so termination no longer depends on the
// Sessions pane having loaded.
const sessionRowSeenIds = new Set();
// IDs the daemon answered "no row" for — probed at most once per page
// load (old logs reference retired `parent`/`parent-session` placeholders,
// and live Claude Code Task children get non-addressable `task-*` ids).
// Cleared the moment a row for the ID arrives, so late-created sessions
// self-heal.
const sessionRelationshipHydrationUnresolved = new Set();
let processingLogReplay = false;
let logReplayAppendBatch = null;
const sessionMetadataById = new Map();
let promptTargetLogBadgeRenderedTarget = null;
let promptTargetLogBadgeScheduledTarget = null;
let promptTargetLogBadgeRefreshFrame = 0;
const sessionUsageById = new Map();
let latestGlobalUsage = null;
let dashboardProjectRoot = '';
let sessionRelationshipRenderHandle = 0;
let sessionWindowGridFitRenderHandle = 0;
let sessionGoalTicker = null;
let sessionVitalsTicker = null;
// Cache-expiry alert dedupe: session id → the lastActivityEpoch already
// alerted for (one alert per idle period).
const sessionCacheExpiryAlerts = new Map();
// Rate-limit status transition tracking: session id → Map(window label →
// last-seen status severity '', 'warn', 'crit'). First observation per
// session seeds silently (no toasts for pre-existing warnings on page
// load); alerts fire only on live escalations. See
// maybeAlertLimitTransitions (39-session-windows.js).
const sessionLimitStatusSeen = new Map();
// Arrival order for explicit limit snapshots. Late identity linkage must
// not resurrect an older alias's limits over a newer clear.
let sessionLimitsSnapshotSequence = 0;
// Escalations awaiting the coalesced limit toast: session id → worst
// pending entry. Flushed on a debounce so near-simultaneous warnings
// from many sessions (one account limit hits them together) become ONE
// toast, with a cooldown between flushes.
const pendingLimitAlerts = new Map();
let limitAlertFlushTimer = null;
let lastLimitAlertFlushMs = 0;
let activeLimitStatusToast = null;
const SESSION_WINDOW_RENDER_LIMIT = 600;
const SESSION_WINDOW_PREPEND_CHUNK = 300;
// In-memory history behind the render window. Long-running sessions used
// to grow this without bound; beyond the limit the head is dropped (older
// entries remain reachable through the remote paging path) with hysteresis
// so the trim doesn't run on every append.
const SESSION_WINDOW_HISTORY_LIMIT = 5000;
const SESSION_WINDOW_HISTORY_RETAIN = 4000;
const SESSION_WINDOW_TOP_LOAD_THRESHOLD_PX = 64;
const SESSION_WINDOW_STATE_KEY = 'intendant_session_windows_v1';
const SESSION_WINDOW_RESTORE_LIMIT = 6;
const SESSION_WINDOW_RESTORE_LOG_LIMIT = 250;
const SESSION_TEXT_SIGNATURE_CHAR_LIMIT = 8192;
const SESSION_RENDERED_SIGNATURE_CHAR_LIMIT = 4096;
// First heading of the supervision addendum the wrapper appends to an
// external backend's first prompt. A backend-native transcript user row
// can carry the prompt WITH this addendum while the wrapper's own user
// row logs it net (older daemons serve the raw rollout text; current
// ones strip at parse) — the transcript dedupe aliases the pre-marker
// text so the two lanes pair across that skew. Static mirror of the
// Rust source (CLAUDE_CODE_BOOTSTRAP_ADDENDUM_MARKER, claude_code.rs);
// a daemon-side parity test pins the two byte-for-byte.
const SESSION_SUPERVISION_ADDENDUM_MARKER = '### Intendant Supervision';
const STATION_ACTIVITY_TEXT_CHAR_LIMIT = 1200;
const STATION_ANCHOR_DETAIL_CHAR_LIMIT = 2000;
// 0 = collapsed replay/hydration output rows NEVER carry their text in the
// DOM — expand renders it from _deferredCommandOutputStore. No consumer
// reads a hidden .command-output-body (copy uses logEntryCopyTextByEntry
// refs; transcript signatures exclude output records; Station reads the
// pushed event objects), so hidden full text was pure node weight.
const COMMAND_OUTPUT_EAGER_RENDER_CHAR_LIMIT = 0;
const SESSION_PENDING_ACTIVE_MS = 30000;
const SESSION_METADATA_REFRESH_MS = 15000;
const SESSION_WINDOW_GRID_HEIGHT_KEY = 'intendant_session_window_grid_height_v3';
const SESSION_WINDOW_GRID_MIN_HEIGHT = 180;
const SESSION_WINDOW_GRID_FIT_MIN_HEIGHT = 72;
const CONCURRENT_LOG_MIN_HEIGHT = 180;
const SESSION_WINDOW_GRID_DEFAULT_RATIO = 0.5;
const SESSION_WINDOW_GRID_MAX_RATIO = 0.8;
const SESSION_ATTACH_STATUS_FRESH_MS = 15000;
const SESSION_RELATIONSHIP_KINDS = new Set(['side', 'fork', 'subagent']);
const CONCURRENT_LOG_MODE_NORMAL = 'normal';
const CONCURRENT_LOG_MODE_MINIMIZED = 'minimized';
const CONCURRENT_LOG_MODE_MAXIMIZED = 'maximized';
const CONCURRENT_LOG_MODE_KEY = 'intendant_concurrent_log_mode_v1';
let sessionMetadataRefreshTimer = null;
let sessionMetadataRefreshInFlight = null;
let sessionWindowGridHeightPx = readStoredSessionWindowGridHeight();
let sessionWindowGridResizeDrag = null;
let concurrentLogMode = readStoredConcurrentLogMode();
let concurrentLogFitToSessionWindows = true;
let concurrentLogDetachedFragment = null;
let concurrentLogDetachedScrollTop = 0;
let restoredPersistedSessionWindows = false;
let restoringPersistedSessionWindows = false;
const sessionWindowRestoreInFlight = new Set();
const externalSessionWindowSyncInFlight = new Set();
const externalSessionWindowSyncLastAt = new Map();
const externalSessionWindowSyncTimers = new Map();
const EXTERNAL_SESSION_WINDOW_SYNC_COOLDOWN_MS = 1500;
let currentSessionDetail = null;
let currentSessionDetailContext = null;
let pendingApprovalId = null;
let pendingApprovalSessionId = '';
// Host of the peer daemon that raised the shown approval; '' = local.
// Peer approvals fold into the same panel + queue (RC-C2), decided via
// api_peer_approval instead of the local session-control lane.
let pendingApprovalHostId = '';
let steerCounter = 0;
let followUpCounter = 0;
const pendingFollowUpsById = new Map();
let editMessageDraft = null;
const approvalSessionIds = new Map();

// Terminal (lazy)

// Multi-host: stable identity of the daemon serving this dashboard.
// Resolved from the Agent Card at startup.
//
// `selfPeerId` is the routing key — the full PeerId string from
// `card.id` (e.g. "intendant:nicks-mac"). Used as the host_id value
// stored on daemon entries, as the cache key in `hostStatsCache`,
// and as the self check in every "is this the self entry?" routing
// site. Two peers sharing a label stay distinct because the
// PeerId's kind prefix plus the server-assigned label uniqueness
// make it a stable identifier, and a renamed daemon keeps the same
// id-format stability.
//
// `selfHostLabel` is the display name — the short human-readable
// label from `card.label`. Used only in UI strings (status bar,
// dropdown options, row labels). Can change across restarts
// without affecting routing because the id is the stable key.
let selfPeerId = 'local';
let selfHostLabel = 'local';
let selfGitSha = '';
let selfVersion = '';

// Pure-client UI toggles and filters that persist across refreshes
// via localStorage. Declared up front so any `let` initializers below
// that read from localStorage (e.g. `activeHostFilter`) can reference
// these without hitting a JS temporal-dead-zone error.
const DIRECT_MODE_KEY = 'intendant_direct_mode';
const VERBOSITY_KEY = 'intendant_verbosity';
const HOST_FILTER_KEY = 'intendant_host_filter';
const SESSIONS_FILTER_PROJECT_KEY = 'intendant_sessions_filter_project';
const SESSIONS_FILTER_SOURCE_KEY = 'intendant_sessions_filter_source';
const SESSIONS_FILTER_STATUS_KEY = 'intendant_sessions_filter_status';
const SESSIONS_SHOW_SUBAGENTS_KEY = 'intendant_sessions_show_subagents';
// Message-lane superseded toggle (flagged; 57-sessions-message-search.js).
const SESSIONS_MSG_SUPERSEDED_KEY = 'intendant_sessions_msg_superseded';
const SESSIONS_DEEP_FILTER_PROJECT_KEY = 'intendant_sessions_deep_filter_project';
const SESSIONS_DEEP_FILTER_SOURCE_KEY = 'intendant_sessions_deep_filter_source';
const SESSIONS_DEEP_FILTER_STATUS_KEY = 'intendant_sessions_deep_filter_status';
// Keep persisted source filters in sync with the rendered checkboxes.
const SESSION_SOURCE_FILTER_OPTIONS = Array.from(
  document.querySelectorAll('#filter-session-source-menu input[type="checkbox"]'),
  input => ({ value: input.value, label: input.closest('label').textContent.trim(), plural: 'sources' })
);
const SESSION_STATUS_FILTER_OPTIONS = [
  { value: 'active', label: 'Active', plural: 'statuses' },
  { value: 'idle', label: 'Idle', plural: 'statuses' },
  { value: 'resident', label: 'Resident', plural: 'statuses' },
  { value: 'completed', label: 'Completed', plural: 'statuses' },
  { value: 'failed', label: 'Failed', plural: 'statuses' },
  { value: 'abandoned', label: 'Abandoned', plural: 'statuses' },
  { value: 'interrupted', label: 'Interrupted', plural: 'statuses' },
];
let sessionProjectFilterOptionsCache = [];

// Current Activity host filter selection. Empty string = show all
// hosts. Otherwise matches log entries whose `data-host-id` equals
// this value. Persisted to localStorage so it survives refreshes.
let activeHostFilter = localStorage.getItem(HOST_FILTER_KEY) || '';

// Multi-host: latest `update_usage` payload per host_id. Primary's
// payload is stored under selfPeerId (replaces any earlier 'local'
// entry once the Agent Card resolves). Secondaries store under their
// own host_id (also a PeerId). The Stats host picker reads from this
// cache on switch so you can inspect any daemon's usage without
// round-tripping the WS.
const hostStatsCache = new Map();

// Current Stats tab host selection. Empty string or selfPeerId → self.
let activeStatsHost = '';

// Multi-host: list of configured secondary daemons. Each entry:
//   { host_id, label, url, connected }
// Hydrated from `GET /api/peers` — the server-side PeerRegistry is
// the single source of truth. Per-peer events flow through the
// primary `/ws` push pipeline tagged with `host_id`; the browser
// no longer opens its own WebSocket per secondary. The self host
// (the daemon serving app.html) isn't in this list — it's implicit
// and always rendered first in the UI.
const DAEMONS_KEY = 'intendant_daemons';
const DASHBOARD_TRANSPORT_KEY = 'intendant_dashboard_transport';
const ACCESS_FLEET_KEY = 'intendant_access_fleet_v1';
const DASHBOARD_ACCESS_PAGE_MODE = /^\/access\/?$/i.test(window.location.pathname || '');
// The hosted-origin dashboard experiment is retired. Keep the vocabulary for
// the remaining trusted daemon-origin transport code, but make URL parameters unable
// to activate it in the default daemon bundle. Connect serves a separate,
// discovery-only page and never this SPA.
const DASHBOARD_CONNECT_MODE = false;
const DASHBOARD_CONNECT_DAEMON_ID = '';
const DASHBOARD_CONNECT_SIGNALING_BASE = '';
if (DASHBOARD_ACCESS_PAGE_MODE) {
  document.body?.classList.add('access-page');
  document.title = 'Intendant Access';
}
let daemons = [];
// ---- Global operating target (RC-C1) ----
// One dashboard, one "operating <host>" selection. The per-pane host
// pickers (Shell, Files, Transfers, Sessions, Stats) publish into and
// follow this instead of each owning a private selection; panes with a
// wider domain (the Shell's cloud exec hosts, which are not daemons)
// may show a pane-local override without moving the global. '' = the
// local daemon (self). Change notifications ride a
// `ui2:target-changed` CustomEvent on document.
let globalTargetHostId = '';
function normalizeTargetHostId(hostId) {
  const id = String(hostId == null ? '' : hostId).trim();
  if (!id || id === 'local' || id === 'self') return '';
  if (typeof selfPeerId !== 'undefined' && selfPeerId && id === selfPeerId) return '';
  return id;
}
function currentGlobalTargetHostId() {
  return globalTargetHostId;
}
function globalTargetIsLocal() {
  return globalTargetHostId === '';
}
function peerEntryForHost(hostId) {
  const id = normalizeTargetHostId(hostId);
  if (!id) return null;
  return daemons.find((d) => d.host_id === id) || null;
}
function setGlobalTargetHost(hostId, opts) {
  const next = normalizeTargetHostId(hostId);
  // Only daemon targets participate: '' (self) or a known peer row.
  if (next && !peerEntryForHost(next)) return false;
  if (next === globalTargetHostId) return true;
  globalTargetHostId = next;
  try {
    document.dispatchEvent(
      new CustomEvent('ui2:target-changed', {
        detail: { hostId: next, source: (opts && opts.source) || '' },
      }),
    );
  } catch (_e) {
    /* CustomEvent is universal in shipped engines; never let a
       dispatch failure strand the selection itself. */
  }
  return true;
}
// Honest-affordance helpers: what the peer advertised about OUR grant
// and about the live link. Unknown grant (older peer, or the echo not
// yet folded) is "act and report", never denial; unknown link means no
// media promise.
function peerGrantOperations(hostId) {
  const entry = peerEntryForHost(hostId);
  const ops = entry && entry.grant && Array.isArray(entry.grant.operations)
    ? entry.grant.operations
    : null;
  return ops;
}
function peerAllowsOperation(hostId, operationId) {
  const ops = peerGrantOperations(hostId);
  if (!ops) return true; // unknown → optimistic, outcome reported honestly
  return ops.includes(operationId);
}
function peerLinkTransportClass(hostId) {
  const entry = peerEntryForHost(hostId);
  return entry && entry.link && entry.link.transport_class
    ? String(entry.link.transport_class)
    : '';
}
// Media/datachannel affordances render from the transport class of the
// live link — never from the peer row existing. Absent link info on a
// connected row (daemon predating the field) keeps today's behavior.
function peerLinkSupportsMedia(hostId) {
  const cls = peerLinkTransportClass(hostId);
  return cls !== 'relayed';
}
let dashboardAccessTargets = [];
let dashboardAccessOverview = null;
let accessUserClientGrantSubmitting = false;
const accessGrantLifecycleSubmitting = new Set();
let accessFleetHostedSyncTimer = null;
let accessFleetHostedSyncInFlight = false;
let accessFleetHostedSyncDirty = false;
let accessFleetHostedCsrfToken = '';
let dashboardControlTransport = null;
let dashboardTransport = null;
let dashboardServerMessageDispatcher = null;
// Frame types the daemon has denied for this connection's grant — each
// surfaces one toast per page load (the server re-sends the denial frame
// on every attempt; repeating the toast would just nag).
const wsDeniedToastShown = new Set();
let dashboardControlEventsActive = false;
let dashboardControlLastError = '';
// Coarse failure class for dashboardControlLastError so panes can give
// honest guidance: 'refused' (the daemon itself rejected the offer),
// 'transport' (answer received but ICE/DTLS/DataChannel never became
// ready), 'signaling' (no answer at all), or '' (unclassified).
let dashboardControlLastErrorKind = '';
let dashboardConnectReconnectTimer = null;
let dashboardConnectReconnectAttempt = 0;
let dashboardConnectReconnectInFlight = false;
let dashboardConnectReconnectReason = '';
let dashboardConnectReconnectNextUnixMs = 0;
let filesDownloadAbort = null;
let filesTransferSeq = 0;
let filesTransferRunnerActive = false;
// Declared with the rest of the transfer state: a #files deep link runs
// switchTab('files') → renderFilesTransfers() during script evaluation,
// before a declaration further down would have been initialized (TDZ).
let filesTransfersRenderScheduled = false;
const filesTransfers = [];
const filesStagedUploads = new Map();
const peerFileTransferConnections = new Map();
const peerDashboardControlConnections = new Map(); // hostId|sessionId -> PeerDashboardControlConnection
const peerDashboardControlConnectionsByHost = new Map(); // hostId -> PeerDashboardControlConnection
// Same deep-link TDZ rule for #stats: fragment 48's initial route apply
// runs switchTab('stats') → renderStatsForActiveHost() →
// loadAllSessionsUsage() during script evaluation, before fragment 53's
// top-level declarations initialize. The usage-corpus TTL state
// therefore lives here with the rest of the early state.
const STATS_USAGE_FORCE_TTL_MS = 45_000;
const statsUsageCorpusFetchedAt = new Map(); // hostId -> last real fetch (ms)
// Deep-link TDZ rule, #files instance (caught by the CI deep-link boot
// probe): fragment 48's route apply reaches fragment 49's control-lane
// helpers (dashboardControlTransportEnabled /
// dashboardControlTunnelIsPrimaryEventLane) during script evaluation.
let dashboardControlAutoFallback = false;
let dashboardLegacyWsConnected = false;
let dashboardLegacyWsEverConnected = false;
// Deep-link TDZ rule, #access/daemons instance: fragment 48's route apply
// runs switchTab('access') → renderDaemonsList() → renderDaemonsListTail()
// during script evaluation, before fragment 50's top-level declarations
// initialize. The host-options render signature (see renderDaemonsListTail
// in 50-control-transport.js) therefore lives here with the early state.
let daemonsListHostOptionsSig = null;
let filesTransferDbPromise = null;
const FILES_TRANSFER_STATE_KEY = 'intendant.files.transfers.v2';
const FILES_TRANSFER_DB_NAME = 'intendant-files-transfers-v2';
const FILES_TRANSFER_DB_VERSION = 1;
const DASHBOARD_EVENT_DEDUPE_MS = 2000;
const DASHBOARD_CONTROL_MAX_CHUNKED_RESPONSE_BYTES = 128 * 1024 * 1024;
const DASHBOARD_CONTROL_MAX_BYTE_STREAM_BYTES = 128 * 1024 * 1024;
const DASHBOARD_CONTROL_UPLOAD_CHUNK_BYTES = 16 * 1024;
const DASHBOARD_CONTROL_UPLOAD_BUFFER_HIGH_BYTES = 1024 * 1024;
// Item F4: watermark above which continuous pointer moves ('mm') falling
// back onto the shared reliable tunnel are dropped instead of queued —
// 16 KB is already dozens of queued moves; beyond it, replaying stale
// positions in order reads as remote-control lag, so latest-wins drops
// are the honest choice. Discrete input (kd/ku/md/mu) is never dropped.
const DASHBOARD_CONTROL_INPUT_MOVE_DROP_BUFFERED_BYTES = 16 * 1024;
const DASHBOARD_RANGED_DOWNLOAD_CHUNK_BYTES = 2 * 1024 * 1024;
const DASHBOARD_RANGED_DOWNLOAD_MAX_BYTES = 512 * 1024 * 1024;
const DASHBOARD_CONTROL_BINDING_CLOCK_SKEW_MS = 30000;
const DASHBOARD_CONNECT_RECONNECT_MIN_MS = 1000;
const DASHBOARD_CONNECT_RECONNECT_MAX_MS = 15000;
const dashboardRecentServerMessageKeys = new Map();
const DASHBOARD_DEDUPABLE_EVENT_NAMES = new Set([
  // Idempotent lifecycle/state events that can arrive over both the legacy
  // WebSocket and the Connect event stream during transport migration.
  'turn_started',
  'done_signal',
  'task_complete',
  'round_complete',
  'session_started',
  'session_identity',
  'session_relationship',
  'session_capabilities',
  'session_goal',
  'session_pr_published',
  'session_vitals',
  'session_attached',
  'session_ended',
  'status',
  'approval_required',
  'approval_resolved',
  'user_question',
  'follow_up_status',
  'user_message_edit_status',
  'user_message_rewind',
  'steer_requested',
  'steer_queued',
  'steer_accepted',
  'steer_delivered',
  'steer_cancelled',
  'display_ready',
  'display_resize',
  'display_capture_lost',
  'display_approval_pending',
  'user_display_granted',
  'user_display_revoked',
  'display_request_raised',
  'display_request_resolved',
  'shared_view',
  // Unique note_id per note makes the JSON.stringify dedupe key exact.
  'session_note',
  // Same shape: unique notification id per event.
  'user_notification',
  'recording_started',
  'recording_stopped',
  'recording_deleted',
  'recording_error',
  // Unique event_id per action: dual-lane duplicates dedupe by id while
  // two real identical clicks (distinct ids) both render.
  'cu_action',
  'external_agent_changed',
  'autonomy_changed',
  'codex_thread_action_requested',
  'codex_thread_action_result',
  'session_rename_result',
  'session_fork_result',
  'session_agent_config_result',
  'codex_config_changed',
  'claude_config_changed',
  'kimi_config_changed',
  'usage',
  'usage_update',
  'presence_usage_update',
  'live_usage_update',
  'browser_workspace_changed',
  'upload_ready',
  'upload_deleted',
  'file_changed',
  'snapshot_created',
  'rolled_back',
  'redone',
  'history_pruned',
  'conversation_rolled_back',
  'peer_added',
  'peer_removed',
  'peer_state_changed',
  'capacity_state',
]);
const DASHBOARD_CONTROL_MSG_RPC_ACTIONS = new Set([
  'set_autonomy',
  'set_approval_rule',
  'set_external_agent',
  'set_codex_command',
  'set_codex_managed_command',
  'set_codex_sandbox',
  'set_codex_approval_policy',
  'set_codex_model',
  'set_claude_model',
  'set_claude_effort',
  'set_claude_permission_mode',
  'set_claude_allowed_tools',
  'set_kimi_command',
  'set_kimi_model',
  'set_kimi_thinking',
  'set_kimi_permission_mode',
  'set_kimi_plan_mode',
  'set_kimi_swarm_mode',
  'set_kimi_allowed_tools',
  'set_codex_reasoning_effort',
  'set_codex_service_tier',
  'set_codex_web_search',
  'set_codex_network_access',
  'set_codex_writable_roots',
  'set_codex_managed_context',
  'set_codex_context_archive',
  'set_verbosity',
]);
const DASHBOARD_SESSION_CONTROL_MSG_RPC_ACTIONS = new Set([
  'approve',
  'deny',
  'skip',
  'approve_all',
  'answer_question',
  'rename_session',
  'configure_session_agent',
  'stop_session',
  'restart_session',
  'reload_credentials',
  'reload_credentials_all',
  'create_session',
  'start_task',
  'resume_session',
  'fork_session_at_anchor',
  'follow_up',
  'cancel_follow_up',
  'edit_user_message',
  'interrupt',
  'steer',
  'cancel_steer',
]);
const DASHBOARD_ACTION_MSG_RPC_ACTIONS = new Set([
  'codex_thread_action',
  'take_display',
  'release_display',
  'grant_user_display',
  'revoke_user_display',
  'resolve_display_request',
  'create_virtual_display',
  'create_browser_workspace',
  'close_browser_workspace',
  'acquire_browser_workspace',
  'release_browser_workspace',
  'setup_debug_screen',
  'teardown_debug_screen',
  'start_debug_recording',
  'stop_debug_recording',
  'start_recording',
  'stop_recording',
  'delete_recording',
  'set_diagnostics_visual_marker',
]);

/* ── Browser client identity key ──
   The durable identity of this browser *on this origin*: a WebCrypto P-256
   keypair whose non-extractable private key lives in IndexedDB. Because
   browser storage is origin-scoped, a key created under one origin can
   never be wielded by code served from any OTHER origin — which is what
   lets daemons weight key-bound sessions by their enrollment origin's
   provenance (see docs/src/trust-architecture.md). Honest limit: origin
   scoping is only as strong as the origin's own naming — whoever can
   present a valid certificate for the origin's name IS the origin to this
   browser (the first-contact rungs in docs/src/trust-tiers.md). Offers
   carry the public key plus a signature over (daemon id, client nonce,
   sdp digest, timestamp); daemons resolve the key fingerprint against
   their local IAM. */

const CLIENT_IDENTITY_DB = 'intendant-client-identity';
const CLIENT_IDENTITY_STORE = 'keys';
const CLIENT_IDENTITY_RECORD = 'v1';
let clientIdentityCache = null;
let clientIdentityLoad = null;

function clientIdentitySupported() {
  return Boolean(window.isSecureContext && crypto?.subtle && window.indexedDB);
}

function clientIdentityOpenDb() {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open(CLIENT_IDENTITY_DB, 1);
    req.onupgradeneeded = () => {
      if (!req.result.objectStoreNames.contains(CLIENT_IDENTITY_STORE)) {
        req.result.createObjectStore(CLIENT_IDENTITY_STORE);
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error || new Error('indexedDB open failed'));
  });
}

function clientIdentityDbGet(db) {
  return new Promise((resolve, reject) => {
    const tx = db.transaction(CLIENT_IDENTITY_STORE, 'readonly');
    const req = tx.objectStore(CLIENT_IDENTITY_STORE).get(CLIENT_IDENTITY_RECORD);
    req.onsuccess = () => resolve(req.result || null);
    req.onerror = () => reject(req.error || new Error('indexedDB read failed'));
  });
}

function clientIdentityDbPut(db, record) {
  return new Promise((resolve, reject) => {
    const tx = db.transaction(CLIENT_IDENTITY_STORE, 'readwrite');
    tx.objectStore(CLIENT_IDENTITY_STORE).put(record, CLIENT_IDENTITY_RECORD);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error || new Error('indexedDB write failed'));
  });
}

function clientIdentityDbDelete(db) {
  return new Promise((resolve, reject) => {
    const tx = db.transaction(CLIENT_IDENTITY_STORE, 'readwrite');
    tx.objectStore(CLIENT_IDENTITY_STORE).delete(CLIENT_IDENTITY_RECORD);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error || new Error('indexedDB delete failed'));
  });
}

async function clientIdentityFingerprint(publicRaw) {
  const digest = await crypto.subtle.digest('SHA-256', publicRaw);
  return dashboardBytesToBase64Url(new Uint8Array(digest));
}

/* Load (or create on first use) this origin's identity key. Returns
   { privateKey, publicRawB64u, fingerprint, createdAtMs } or null when the
   platform cannot hold one (non-secure context, storage disabled). */
async function clientIdentityGet() {
  if (clientIdentityCache) return clientIdentityCache;
  if (!clientIdentitySupported()) return null;
  if (!clientIdentityLoad) {
    clientIdentityLoad = (async () => {
      try {
        const db = await clientIdentityOpenDb();
        let record = await clientIdentityDbGet(db);
        if (!record?.privateKey || !record?.publicRaw) {
          const pair = await crypto.subtle.generateKey(
            { name: 'ECDSA', namedCurve: 'P-256' },
            false,
            ['sign']
          );
          const publicRaw = await crypto.subtle.exportKey('raw', pair.publicKey);
          record = {
            privateKey: pair.privateKey,
            publicRaw,
            createdAtMs: Date.now(),
          };
          await clientIdentityDbPut(db, record);
        }
        db.close();
        const publicBytes = new Uint8Array(record.publicRaw);
        clientIdentityCache = {
          privateKey: record.privateKey,
          publicRawB64u: dashboardBytesToBase64Url(publicBytes),
          fingerprint: await clientIdentityFingerprint(record.publicRaw),
          createdAtMs: record.createdAtMs || 0,
        };
        return clientIdentityCache;
      } catch (err) {
        console.warn('[client-identity] unavailable:', err?.message || err);
        return null;
      } finally {
        clientIdentityLoad = null;
      }
    })();
  }
  return clientIdentityLoad;
}

async function clientIdentityReset() {
  clientIdentityCache = null;
  if (!clientIdentitySupported()) return;
  const db = await clientIdentityOpenDb();
  await clientIdentityDbDelete(db);
  db.close();
}

/* ── Signed fleet records (trust architecture phase 5) ──
   Fleet entries that round-trip through the hosted metadata store are
   signed with this browser's identity key and verified on read. That detects
   alteration under the current key, but the key travels inside the record:
   without an owner/device trust set, a malicious store can substitute a new
   internally valid self-signed record on another device. Provenance is
   display metadata only — authority always stays with the target daemon. */

function accessFleetRecordPayload(record, signedAt, version = 2) {
  // v3 (encrypted records): the URL fields travel ONLY inside enc_fields,
  // so the signed lines pin them to empty — decrypting into the in-memory
  // record never invalidates the signature.
  // v4 folds the enc line in unconditionally (may be empty) and appends
  // the daemon's owner-set trust tier, so alteration under the same signer
  // cannot relabel an integrated box without breaking the signature.
  // v5 appends the owner's PETNAME for the daemon — the name the owner
  // chose, bound under that record's signer. It does not make the self-carried
  // signer an owner-trusted identity on a different browser.
  const enc = version >= 3 ? String(record.enc_fields || '') : '';
  const blank = version >= 3 && enc;
  const lines = [
    version >= 5 ? 'intendant-fleet-record-v5'
      : version >= 4 ? 'intendant-fleet-record-v4'
        : version >= 3 ? 'intendant-fleet-record-v3'
          : version >= 2 ? 'intendant-fleet-record-v2' : 'intendant-fleet-record-v1',
    String(record.host_id || record.id || ''),
    String(record.label || ''),
    blank ? '' : String(record.url || ''),
    blank ? '' : String(record.ws_url || ''),
    blank ? '' : String(record.browser_tcp_via_url || ''),
    String(record.connect_daemon_id || ''),
  ];
  // v2 adds the daemon-advertised rendezvous base (phase 7) so a synced
  // device connects through the daemon's own rendezvous, not a default.
  if (version >= 2) lines.push(String(record.connect_signaling_base || ''));
  if (version >= 3) lines.push(enc);
  if (version >= 4) lines.push(String(record.tier || ''));
  if (version >= 5) lines.push(String(record.petname || ''));
  lines.push(String(signedAt));
  return new TextEncoder().encode(lines.join('\n'));
}

/* ── Encrypted fleet sync (trust architecture phase 5 follow-on) ──
   The WebAuthn PRF extension turns the account passkey into a secret the
   server never sees; passkeys sync across a user's devices, so every
   device can derive the same AES-GCM key and the hosted store holds only
   ciphertext for the private fields (daemon URLs). No PRF support — or a
   device that hasn't unlocked — degrades to blank URLs with the record
   otherwise intact and verifiable. */

const FLEET_PRF_SESSION_KEY = 'intendant_fleet_prf_v1';
const FLEET_ENC_PREFIX = 'enc1:';
let accessFleetAesKey = null;

async function accessFleetEncryptionKey() {
  if (accessFleetAesKey) return accessFleetAesKey;
  try {
    const prfB64u = sessionStorage.getItem(FLEET_PRF_SESSION_KEY) || '';
    if (!prfB64u || !crypto?.subtle) return null;
    const hkdf = await crypto.subtle.importKey(
      'raw', dashboardBase64UrlToBytes(prfB64u), 'HKDF', false, ['deriveKey']
    );
    accessFleetAesKey = await crypto.subtle.deriveKey(
      {
        name: 'HKDF',
        hash: 'SHA-256',
        salt: new TextEncoder().encode('intendant-fleet-sync-v1'),
        info: new TextEncoder().encode('fleet-enc'),
      },
      hkdf,
      { name: 'AES-GCM', length: 256 },
      false,
      ['encrypt', 'decrypt']
    );
    return accessFleetAesKey;
  } catch (err) {
    console.warn('[fleet-sync] encryption key unavailable:', err?.message || err);
    return null;
  }
}

function accessFleetEncryptionAvailable() {
  return Boolean(sessionStorage.getItem(FLEET_PRF_SESSION_KEY));
}

/* The hosted copy of a record: URL fields sealed into enc_fields when the
   key is present; the local store keeps plaintext. */
async function accessFleetEncryptRecord(record) {
  const key = await accessFleetEncryptionKey();
  if (!key) return record;
  const secret = {
    url: String(record.url || ''),
    ws_url: String(record.ws_url || ''),
    browser_tcp_via_url: String(record.browser_tcp_via_url || ''),
  };
  if (!secret.url && !secret.ws_url && !secret.browser_tcp_via_url && !record.enc_fields) {
    return record;
  }
  try {
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const ciphertext = await crypto.subtle.encrypt(
      { name: 'AES-GCM', iv },
      key,
      new TextEncoder().encode(JSON.stringify(secret))
    );
    return {
      ...record,
      url: '',
      ws_url: '',
      browser_tcp_via_url: '',
      enc_fields: `${FLEET_ENC_PREFIX}${dashboardBytesToBase64Url(iv)}:${dashboardBytesToBase64Url(new Uint8Array(ciphertext))}`,
    };
  } catch (err) {
    console.warn('[fleet-sync] record encryption failed:', err?.message || err);
    return record;
  }
}

/* Fill the in-memory record from its envelope when the key is available;
   otherwise mark it locked (URLs stay blank, everything else works). */
async function accessFleetDecryptRecord(record) {
  const enc = String(record?.enc_fields || '');
  if (!enc.startsWith(FLEET_ENC_PREFIX)) return record;
  const key = await accessFleetEncryptionKey();
  if (!key) return { ...record, fleet_locked: true };
  try {
    const [ivB64u, ctB64u] = enc.slice(FLEET_ENC_PREFIX.length).split(':');
    const plaintext = await crypto.subtle.decrypt(
      { name: 'AES-GCM', iv: dashboardBase64UrlToBytes(ivB64u) },
      key,
      dashboardBase64UrlToBytes(ctB64u)
    );
    const secret = JSON.parse(new TextDecoder().decode(plaintext));
    return {
      ...record,
      url: String(secret.url || ''),
      ws_url: String(secret.ws_url || ''),
      browser_tcp_via_url: String(secret.browser_tcp_via_url || ''),
      fleet_locked: false,
    };
  } catch (err) {
    console.warn('[fleet-sync] record decryption failed:', err?.message || err);
    return { ...record, fleet_locked: true };
  }
}

async function accessFleetSignRecord(record) {
  const identity = await clientIdentityGet();
  if (!identity) return record;
  const signedAt = Date.now();
  try {
    // Sign at the lowest version that covers the record's fields: a
    // record without newer fields keeps its older shape, so a hosted
    // store that predates a field (and would strip it) only downgrades
    // the records that carry it, not the whole fleet.
    const version = String(record.petname || '').trim() ? 5
      : String(record.tier || '').trim() ? 4
        : (record.enc_fields ? 3 : 2);
    const signature = await crypto.subtle.sign(
      { name: 'ECDSA', hash: 'SHA-256' },
      identity.privateKey,
      accessFleetRecordPayload(record, signedAt, version)
    );
    return {
      ...record,
      record_key: identity.publicRawB64u,
      record_sig: dashboardBytesToBase64Url(new Uint8Array(signature)),
      record_signed_at_unix_ms: signedAt,
    };
  } catch (err) {
    console.warn('[fleet-sync] record signing failed:', err?.message || err);
    return record;
  }
}

/* host_id → 'verified' | 'signed' | 'unverified' | 'hosted-claim'. */
const accessFleetProvenance = new Map();

async function accessFleetVerifyRecord(record) {
  if (String(record.source || '') === 'connect_daemon') return 'hosted-claim';
  const key = String(record.record_key || '');
  const sig = String(record.record_sig || '');
  const signedAt = Number(record.record_signed_at_unix_ms || 0);
  if (!key || !sig || !signedAt) return 'unverified';
  try {
    const publicKey = await crypto.subtle.importKey(
      'raw',
      dashboardBase64UrlToBytes(key),
      { name: 'ECDSA', namedCurve: 'P-256' },
      false,
      ['verify']
    );
    let valid = false;
    for (const version of record.enc_fields ? [5, 4, 3, 2, 1] : [5, 4, 2, 1]) {
      valid = await crypto.subtle.verify(
        { name: 'ECDSA', hash: 'SHA-256' },
        publicKey,
        dashboardBase64UrlToBytes(sig),
        accessFleetRecordPayload(record, signedAt, version)
      );
      if (valid) break;
    }
    if (!valid) return 'unverified';
    const mine = clientIdentityCache?.publicRawB64u === key;
    return mine ? 'verified' : 'signed';
  } catch {
    return 'unverified';
  }
}

async function accessFleetRefreshProvenance() {
  if (!clientIdentitySupported()) return;
  let changed = false;
  for (const record of accessFleetRead().targets || []) {
    const id = String(record.host_id || record.id || '').trim();
    if (!id) continue;
    const provenance = await accessFleetVerifyRecord(record);
    if (accessFleetProvenance.get(id) !== provenance) {
      accessFleetProvenance.set(id, provenance);
      changed = true;
    }
  }
  if (changed) renderAccessAdminSummaries();
}

// ── Follow carry: apply on landing ──
//
// Runs at the tail of this fragment — before the session-windows
// fragment reads its persisted state and before the router parses the
// (already-stripped) hash — so a carried tab lands with its windows,
// sub-tab choices, bearer, and draft where the predecessor tab had
// them. The build stamps ride to the handover module for the
// completion-honesty compare (R-A1). Bounded and typed field by field;
// a hostile or garbled blob at worst seeds this tab's own display
// state, exactly like any deep link.
let followArrivalStamps = null;
const followCarryApplied = { windows: 0, subtabs: 0, draft: false, bearer: false };

// One-shot: the handover module takes the stamps for its first-payload
// compare; a second read (or a carry-less load) sees null.
function takeFollowArrivalStamps() {
  const stamps = followArrivalStamps;
  followArrivalStamps = null;
  return stamps;
}

(function applyFollowCarry() {
  const blob = pendingFollowCarry;
  pendingFollowCarry = null;
  if (!blob) return;
  const str = (value, cap) =>
    typeof value === 'string' && value.length <= cap ? value : '';
  try {
    // Open session-window SET: seed the persisted-state key this origin
    // would have written itself; the normal restore path rebuilds the
    // windows from THIS daemon's own catalog (only the set carries).
    const windows = Array.isArray(blob.windows)
      ? blob.windows
          .slice(0, 8)
          .map(record => ({
            session_id: str(record && record.session_id, 128),
            source: str(record && record.source, 64),
          }))
          .filter(record => record.session_id && record.source)
      : [];
    if (windows.length) {
      localStorage.setItem(SESSION_WINDOW_STATE_KEY, JSON.stringify({ windows }));
      followCarryApplied.windows = windows.length;
    }
    // The two sub-tab choices (48-router-settings reads these keys at
    // its own eval, after this fragment; the daemon-side pin holds the
    // literals in parity with the router's constants).
    const subtabs = blob.subtabs && typeof blob.subtabs === 'object' ? blob.subtabs : {};
    const settingsSubtab = str(subtabs.settings, 64);
    const accessSubtab = str(subtabs.access, 64);
    if (settingsSubtab) {
      localStorage.setItem('intendant_settings_subtab', settingsSubtab);
      followCarryApplied.subtabs++;
    }
    if (accessSubtab) {
      localStorage.setItem('intendant_access_subtab', accessSubtab);
      followCarryApplied.subtabs++;
    }
    // R-A4: the legacy federation bearer is per-origin storage — a
    // carried one keeps the LAN-bearer posture working across the hop.
    const bearer = str(blob.bearer, 512);
    if (bearer) {
      setFederationToken(bearer);
      followCarryApplied.bearer = true;
    }
    // The composer draft (guarded follow: the user consented with the
    // draft named). The input exists once the DOM is parsed; value
    // assignment only — never markup.
    const draft = str(blob.draft, 65536);
    if (draft) {
      const applyDraft = () => {
        const input = document.getElementById('new-session-input');
        if (!input || input.value.trim()) return;
        input.value = draft;
        input.dispatchEvent(new Event('input', { bubbles: true }));
        followCarryApplied.draft = true;
      };
      if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', applyDraft);
      } else {
        applyDraft();
      }
    }
    // Pre-swap build stamps for the completion-honesty compare (R-A1:
    // the PAIR — git_sha AND built_at — a same-sha rebuild is a real
    // update on this box).
    const stamps = blob.stamps && typeof blob.stamps === 'object' ? blob.stamps : null;
    if (stamps) {
      const pair = value =>
        value && typeof value === 'object'
          ? { git_sha: str(value.git_sha, 128), built_at: str(value.built_at, 128) }
          : null;
      followArrivalStamps = {
        pred_boot: str(stamps.pred_boot, 128),
        pred: pair(stamps.pred),
        on_disk: pair(stamps.on_disk),
      };
    }
  } catch {
    /* storage unavailable — the tab still lands, just stateless */
  }
})();

// QA readback for the headed follow scenario: what the landing applied.
window.qa = Object.assign(window.qa || {}, {
  followCarryApplied: () => ({ ...followCarryApplied }),
});
