// ── Tab Switching ──
document.querySelectorAll('.tab-btn').forEach(btn => {
  btn.addEventListener('click', () => routeTo(btn.dataset.tab));
});

// Terminal sub-tab switching (Shell).
document.querySelectorAll('#tab-terminal .subtab-btn[data-term-tab]').forEach(btn => {
  btn.addEventListener('click', () => routeTo('terminal', btn.dataset.termTab));
});

// Files sub-tab switching (Editor | Transfers).
document.querySelectorAll('#tab-files .subtab-btn[data-files-tab]').forEach(btn => {
  btn.addEventListener('click', () => routeTo('files', btn.dataset.filesTab));
});
document.getElementById('shell-host-select')?.addEventListener('change', ev => {
  setShellHost(ev.target?.value || SHELL_HOST_ID);
});

document.getElementById('shell-share-btn')?.addEventListener('click', toggleShellShare);

// Settings sub-tab switching (Account | Agent | Debug).
document.querySelectorAll('#tab-settings .subtab-btn[data-settings-tab]').forEach(btn => {
  btn.addEventListener('click', () => routeTo('settings', btn.dataset.settingsTab));
});

// Access sub-tab switching (Overview | People & Devices | Daemons | Peer Trust | Policies | Audit).
document.querySelectorAll('#access-subtabs .subtab-btn[data-access-tab]').forEach(btn => {
  btn.addEventListener('click', () => routeTo('access', btn.dataset.accessTab));
});

// Sessions sub-tab switching (Recent | Deep Search | Worktrees | New Session).
document.querySelectorAll('#sessions-subtabs .subtab-btn[data-sessions-tab]').forEach(btn => {
  btn.addEventListener('click', () => routeTo('sessions', btn.dataset.sessionsTab));
});

// Activity sub-tab switching (Timeline (`log` route key) | Changes | Control).
document.querySelectorAll('#activity-subtabs .subtab-btn[data-activity-tab]').forEach(btn => {
  btn.addEventListener('click', () => routeTo('activity', btn.dataset.activityTab));
});

// ── Hash-based router ──
//
// URL is the source of truth for which tab + sub-tab is active:
//   #activity
//   #stats
//   #terminal           → the interactive shell
//   #terminal/shell     → opens the Shell sub-tab directly
//   #access/overview    → opens unified access administration
//   #settings/agent     → opens the Settings tab on the Agent sub-tab
//
// This gives us three things for free:
//   1. Browser back/forward navigates between tabs
//   2. Refresh preserves the current tab (no localStorage hack needed
//      for main/sub-tab persistence)
//   3. Deep links like `http://host:8765#stats` or
//      `http://host:8765#access/overview` open the dashboard at a
//      specific view - useful for bookmarking multi-host daemons.
//
// We still use localStorage for preferences that aren't navigation
// (verbosity, direct-mode, host filter, sessions filters).

const VALID_TABS = ['activity', 'stats', 'terminal', 'displays', 'station', 'sessions', 'files', 'access', 'vault', 'debug', 'settings', 'agenda', 'memory', 'plugins'];
const VALID_ACTIVITY_SUBTABS = ['log', 'changes', 'control'];
const VALID_TERM_SUBTABS = ['shell'];
const VALID_SETTINGS_SUBTABS = ['accounts', 'computer', 'account', 'agent', 'network', 'debug', 'autonomy', 'security', 'providers', 'presence', 'advanced', 'appearance'];
// ui-v2 (design-overhaul) remaps the three legacy Settings sub-tabs onto
// the four design sections — and back when the flag is off — so both
// generations of deep link keep landing somewhere sensible. 'network'
// stays out of both maps: its Access redirect below handles it.
// Legacy v1-era subtab names in old bookmarks/deep links map onto the
// sections that absorbed them.
const SETTINGS_SUBTAB_ALIASES = { account: 'providers', agent: 'providers', debug: 'advanced' };
function normalizeSettingsSubtab(name) {
  const raw = String(name || '').trim();
  return SETTINGS_SUBTAB_ALIASES[raw] || raw;
}
const ACCESS_SUBTAB_ALIASES = {
  targets: 'daemons',
  invitations: 'peers',
  policies: 'advanced',
  audit: 'advanced',
  grants: 'advanced',
  public: 'advanced',
};
const ACCESS_CANONICAL_SUBTABS = ['overview', 'daemons', 'people', 'peers', 'diagnostics', 'advanced'];
const VALID_ACCESS_SUBTABS = ACCESS_CANONICAL_SUBTABS.concat(Object.keys(ACCESS_SUBTAB_ALIASES));
const VALID_SESSIONS_SUBTABS = ['recent', 'deep', 'worktrees', 'new'];

function normalizeAccessSubtab(name) {
  const raw = String(name || 'overview').trim();
  return ACCESS_SUBTAB_ALIASES[raw] || (ACCESS_CANONICAL_SUBTABS.includes(raw) ? raw : 'overview');
}

function parseRoute() {
  const raw = window.location.hash.slice(1); // strip leading '#'
  if (!raw) {
    return DASHBOARD_ACCESS_PAGE_MODE
      ? { tab: 'access', subtab: 'overview' }
      : { tab: 'activity', subtab: null };
  }
  const [tab, subtab] = raw.split('/');
  if (DASHBOARD_ACCESS_PAGE_MODE && tab !== 'access') {
    return { tab: 'access', subtab: 'overview' };
  }
  if (!VALID_TABS.includes(tab)) return { tab: 'activity', subtab: null };
  if (tab === 'settings' && subtab === 'network') {
    return { tab: 'access', subtab: 'overview' };
  }
  if (tab === 'activity' && subtab && !VALID_ACTIVITY_SUBTABS.includes(subtab)) {
    return { tab, subtab: null };
  }
  if (tab === 'terminal' && subtab && !VALID_TERM_SUBTABS.includes(subtab)) {
    return { tab, subtab: null };
  }
  if (tab === 'files' && subtab && !VALID_FILES_SUBTABS.includes(subtab)) {
    return { tab, subtab: null };
  }
  if (tab === 'settings' && subtab && !VALID_SETTINGS_SUBTABS.includes(subtab)) {
    return { tab, subtab: null };
  }
  if (tab === 'access' && subtab && !VALID_ACCESS_SUBTABS.includes(subtab)) {
    return { tab, subtab: null };
  }
  if (tab === 'sessions' && subtab && !VALID_SESSIONS_SUBTABS.includes(subtab)) {
    return { tab, subtab: null };
  }
  return { tab, subtab: tab === 'access' && subtab ? normalizeAccessSubtab(subtab) : (subtab || null) };
}

function daemonDashboardHref(hash = '#activity') {
  if (DASHBOARD_CONNECT_MODE && DASHBOARD_CONNECT_DAEMON_ID) {
    return '/connect';
  }
  return `/${hash || ''}`;
}

function accessHomeHref(subtab = 'overview') {
  if (DASHBOARD_CONNECT_MODE) return '/access';
  return `/access#access/${normalizeAccessSubtab(subtab)}`;
}

function openAccessHome() {
  if (DASHBOARD_ACCESS_PAGE_MODE) {
    window.location.href = daemonDashboardHref('#activity');
  } else {
    window.location.href = accessHomeHref(activeAccessSubtab || 'overview');
  }
}


function tabDomMatches(tab) {
  const pane = document.getElementById('tab-' + tab);
  const activeButton = document.querySelector('.tab-btn.active');
  const activePane = document.querySelector('.tab-pane.active');
  return Boolean(
    pane &&
    pane.classList.contains('active') &&
    activeButton?.dataset?.tab === tab &&
    activePane === pane
  );
}

// Navigate the dashboard. Updates the URL via history.pushState (so
// back/forward works) and calls the existing switch* functions.
// `subtab` is optional; when omitted, the target tab's default sub-tab
// is used (or preserved if it's already the active one).
function routeTo(tab, subtab) {
  if (tab === 'access' && subtab) subtab = normalizeAccessSubtab(subtab);
  // A live annotation/callout is editable state, not navigation chrome.
  // Refuse the route before changing the URL so a tab click cannot silently
  // discard it or leave the hash claiming a pane we did not open.
  if (activeTab === 'displays' && tab !== 'displays' &&
      typeof window.canDeactivateLiveDisplayWorkspace === 'function' &&
      !window.canDeactivateLiveDisplayWorkspace()) {
    return false;
  }
  const target = subtab ? `${tab}/${subtab}` : tab;
  if (DASHBOARD_ACCESS_PAGE_MODE && tab !== 'access') {
    window.location.href = daemonDashboardHref(`#${target}`);
    return;
  }
  const nextHash = `#${target}`;
  if (window.location.hash !== nextHash) {
    history.pushState(null, '', nextHash);
  }
  // Main tab first so sub-tab logic runs in the correct pane.
  const switched = tab !== activeTab || !tabDomMatches(tab);
  if (switched) {
    switchTab(tab);
  }
  if (tab === 'activity' && subtab) {
    switchActivitySubtab(subtab);
  } else if (tab === 'terminal' && subtab) {
    switchTerminalSubtab(subtab);
  } else if (tab === 'files' && subtab) {
    switchFilesSubtab(subtab);
  } else if (tab === 'access') {
    switchAccessSubtab(subtab || activeAccessSubtab || 'overview');
  } else if (tab === 'settings' && subtab) {
    switchSettingsSubtab(subtab);
  } else if (tab === 'sessions') {
    switchSessionsSubtab(subtab || 'recent');
  }
  if (tab === 'stats' && !switched) {
    renderStatsForActiveHost({ forceSessions: true });
  }
  return true;
}

// Apply the URL's current hash to the actual DOM. Called on initial
// load, and on popstate (back/forward) and hashchange (manual hash
// edit) events.
function applyCurrentRoute() {
  const { tab, subtab } = parseRoute();
  // Normalize the URL if an invalid or partially-valid hash got
  // parsed to a different route. `replaceState` avoids polluting
  // browser history with bogus entries.
  const normalized = subtab ? `#${tab}/${subtab}` : `#${tab}`;
  if (window.location.hash !== normalized && window.location.hash !== '') {
    history.replaceState(null, '', normalized);
  }
  const switched = tab !== activeTab;
  const needsDomApply = !tabDomMatches(tab);
  if (switched || needsDomApply) {
    if (switchTab(tab) === false) {
      // Back/forward or a manually edited hash can bypass routeTo's
      // preflight. Keep the editable Live surface active and restore the
      // URL without creating another history entry.
      history.replaceState(null, '', '#displays');
      return;
    }
  }
  if (tab === 'activity' && subtab) {
    switchActivitySubtab(subtab);
  } else if (tab === 'terminal' && subtab) {
    switchTerminalSubtab(subtab);
  } else if (tab === 'files' && subtab) {
    switchFilesSubtab(subtab);
  } else if (tab === 'access') {
    switchAccessSubtab(subtab || activeAccessSubtab || 'overview');
  } else if (tab === 'settings' && subtab) {
    switchSettingsSubtab(subtab);
  } else if (tab === 'sessions') {
    switchSessionsSubtab(subtab || 'recent');
  }
  if (tab === 'stats' && !switched) {
    renderStatsForActiveHost({ forceSessions: true });
  }
}

window.addEventListener('popstate', applyCurrentRoute);
window.addEventListener('hashchange', applyCurrentRoute);

function switchTab(tabId) {
  // Interactive display input includes a document-level paste handler.
  // Never leave it bound to a stage that is about to become hidden on
  // Station, Sessions, Settings, etc. Activity already moves the canvas
  // into a thumbnail and historically released there; this single entry
  // point makes every navigation path follow the same held-key-flush →
  // authority-release ordering.
  if (activeTab === 'displays' && tabId !== 'displays' &&
      typeof window.deactivateLiveDisplayWorkspace === 'function') {
    if (window.deactivateLiveDisplayWorkspace() === false) return false;
  }
  activeTab = tabId;
  document.querySelectorAll('.tab-btn').forEach(b => b.classList.toggle('active', b.dataset.tab === tabId));
  document.querySelectorAll('.tab-pane').forEach(p => p.classList.toggle('active', p.id === 'tab-' + tabId));
  if (tabId === 'activity') hideBadge('activity');
  if (app) processCommands(app.set_active_tab(tabId));
  stationSetActive(tabId === 'station');
  if (tabId === 'activity' && pendingApprovalId !== null && activeActivitySubtab !== 'log') {
    switchActivitySubtab('log');
  }
  if (tabId === 'terminal') {
    if (activeTermSubtab === 'shell') {
      if (!shellInitialized) initShell();
      // Revisit seam: if the shell exited while the tab was hidden, this
      // spawns a fresh one (no-op when a session is already open).
      else openShellSessionIfPossible();
      if (shellTerm) requestAnimationFrame(() => shellFitAddon && shellFitAddon.fit());
    }
    syncTerminalPaneAccessibility();
  }
  if (tabId === 'activity' || tabId === 'displays') {
    relocateDisplays(tabId);
  }
  syncSessionWindowMetadataRefresh();
  if (tabId === 'sessions' && !sessionsLoaded) {
    loadSessions();
  }
  if (tabId === 'agenda') {
    agendaOnTabShown();
  }
  if (tabId === 'memory') {
    memoryOnTabShown();
  }
  if (tabId === 'plugins') {
    pluginsOnTabShown();
  }
  if (tabId === 'stats') {
    // The explicit refresh below supersedes any render deferred while
    // the pane was hidden (same for files/access) — drop it so the
    // trailing flushPaneRenders doesn't paint twice.
    paneDeferredRenders.delete('stats');
    renderStatsForActiveHost({ forceSessions: true });
  }
  if (tabId === 'files') {
    paneDeferredRenders.delete('files');
    filesIdeOnTabShown();
    refreshFilesDownloadAvailability();
    renderFilesTransfers();
    refreshFilesTransferJobs();
    renderFilesStagedUploads();
    refreshFilesStagedUploads();
  }
  if (tabId === 'settings' && activeSettingsSubtab === 'accounts') {
    refreshAgentAccounts();
  }
  if (tabId === 'settings' && !settingsLoaded) {
    loadSettings();
  }
  if (tabId === 'settings' && !apiKeyStatusLoaded) {
    loadApiKeyStatus();
  }
  if (tabId === 'vault') {
    // ui-v2 destination (the vault sections are re-parented here at boot;
    // under v1 this pane is only reachable by a hand-typed #vault and the
    // render below is a harmless repaint of the sections in Access →
    // Advanced). Vault state changes render eagerly on their own; entering
    // the pane repaints once so lease countdowns are fresh — the renderer
    // itself kicks the lease + custody refreshes.
    paneDeferredRenders.delete('vault');
    renderAccessVaultSection();
  }
  if (tabId === 'access') {
    paneDeferredRenders.delete('access');
    renderDaemonsList();
    renderAccessAdminSummaries();
    refreshAccessOverviewFromApi({ silent: true }).catch(() => {});
    refreshAccessEnrollments({ silent: true }).catch(() => {});
    refreshAccessConnectStatus({ silent: true }).catch(() => {});
    refreshDashboardTabs({ silent: true }).catch(() => {});
    if (activeAccessSubtab === 'diagnostics') renderConnectHealthPanel();
  }
  flushPaneRenders(tabId);
  return true;
}

// ── Settings sub-tabs ──
//
// The Settings tab is split into four sub-tabs (Account, Agent,
// Network, Debug). Switching is purely local DOM — no data reload
// happens when the sub-tab changes, because all settings load in one
// shot via `loadSettings()` on tab open. The save/reset row lives
// outside the panes and always persists the full form.

// Remember the last active sub-tab across page reloads so users don't
// lose their place when the page auto-refreshes.
let activeActivitySubtab = 'log';

function switchActivitySubtab(name) {
  if (activeActivitySubtab === name) return;
  activeActivitySubtab = name;
  // Stamped state for CSS: ui2-activity.css gates the Timeline tools and
  // the Arrange menu on this attribute instead of
  // `:has(.subtab-btn[data-activity-tab="log"].active)` — the subtabs bar
  // sits beside the per-second-ticking Activity panes, and `:has()`
  // registrations there taxed every mutation's style-invalidation walk
  // (derive from the stamp the switcher already owns, don't make the
  // engine infer it). The HTML default is data-active-subtab="log".
  document.getElementById('activity-subtabs')?.setAttribute('data-active-subtab', name);
  document.querySelectorAll('#activity-subtabs .subtab-btn').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.activityTab === name);
  });
  document.getElementById('activity-log-pane')?.classList.toggle('active', name === 'log');
  document.getElementById('activity-context-pane')?.classList.toggle('active', false);
  document.getElementById('activity-managed-pane')?.classList.toggle('active', false);
  document.getElementById('activity-changes-pane')?.classList.toggle('active', name === 'changes');
  document.getElementById('activity-control-pane')?.classList.toggle('active', name === 'control');
  document.getElementById('activity-log-controls')?.classList.toggle('hidden', name !== 'log');
  syncSessionWindowGridControls();
  if (name === 'changes') {
    const badge = document.getElementById('badge-changes');
    if (badge) { badge.style.display = 'none'; badge.textContent = ''; }
    // The shared activation fetch (list + timeline) — the same call the
    // cold-boot re-arm paths in 37-uicommand-changes-control.js and
    // 36-voice-wasm-init.js reuse.
    refreshChangesForActivation();
  }
  if (name === 'control') {
    refreshControlPane();
  }
  return true;
}

let activeSessionsSubtab = 'recent';

function focusNewSessionInput() {
  const input = document.getElementById('new-session-input');
  if (!input) return;
  resizeTaskTextarea(input);
  input.focus();
  if (typeof input.setSelectionRange === 'function') {
    const end = input.value.length;
    input.setSelectionRange(end, end);
  }
}

function switchSessionsSubtab(name) {
  const next = VALID_SESSIONS_SUBTABS.includes(name) ? name : 'recent';
  if (currentSessionDetail) closeSessionDetail();
  activeSessionsSubtab = next;
  document.querySelectorAll('#sessions-subtabs .subtab-btn').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.sessionsTab === next);
  });
  document.querySelectorAll('#tab-sessions .sessions-subtab-panes > .subtab-pane').forEach(pane => {
    pane.classList.toggle('active', pane.id === `sessions-pane-${next}`);
  });
  if (next === 'new') {
    updateNewSessionProjectPrefills();
    // Picker-open re-probe: the AGENT picker's grey-out must reflect a
    // CLI installed since the boot-time probe, not require a daemon
    // restart — the daemon re-stats now and the applier repaints the
    // options when the rows land.
    refreshExternalAgentAvailability({ refresh: true });
    requestAnimationFrame(focusNewSessionInput);
  } else if (next === 'worktrees') {
    if (worktreeHasScannedData(_cachedWorktreeScan)) {
      renderWorktrees(_cachedWorktreeScan);
      if (worktreesLoadInFlight === 'scan') {
        setWorktreesActivityNotice('pending', 'Scanning worktrees...');
      } else if (!worktreesLoadInFlight && (!worktreesAutoRefreshed || worktreesLastScanFailed)) {
        // First pane entry this page load (Station may have preloaded
        // the inventory without refreshing it), or the last background
        // scan died as a request: freshen behind the rendered data
        // instead of trusting it.
        worktreesAutoRefreshed = true;
        loadWorktrees({ forceScan: true });
      } else if (!worktreesLoadInFlight) {
        // Re-entry freshness probe: the browser copy lags the daemon
        // when a background scan outlived the client timeout (its
        // result landed server-side after the error) or another tab
        // scanned — swap in a strictly newer scan, silently otherwise.
        refreshWorktreesIfServerNewer();
      }
    } else {
      // First open per page load: cached-first with a background
      // refresh, never a blocking full scan (auto mode below).
      loadWorktrees(worktreesLoaded ? {} : { auto: true });
    }
  } else if (!sessionsLoaded) {
    loadSessions();
  } else {
    renderSessionsViews();
  }
}

function openNewSessionFromPrompt() {
  const source = document.getElementById('activity-task-input');
  const dest = document.getElementById('new-session-input');
  const draft = source?.value || '';
  if (dest && draft.trim()) {
    dest.value = draft;
  }
  routeTo('sessions', 'new');
  requestAnimationFrame(focusNewSessionInput);
}
window.openNewSessionFromPrompt = openNewSessionFromPrompt;

const SETTINGS_SUBTAB_KEY = 'intendant_settings_subtab';
const ACCESS_SUBTAB_KEY = 'intendant_access_subtab';
let activeSettingsSubtab =
  normalizeSettingsSubtab(localStorage.getItem(SETTINGS_SUBTAB_KEY) || 'accounts');
if (activeSettingsSubtab === 'network') {
  activeSettingsSubtab = 'accounts';
  localStorage.setItem(SETTINGS_SUBTAB_KEY, activeSettingsSubtab);
}
let activeAccessSubtab =
  normalizeAccessSubtab(localStorage.getItem(ACCESS_SUBTAB_KEY) || 'overview');
if (!VALID_ACCESS_SUBTABS.includes(activeAccessSubtab)) {
  activeAccessSubtab = 'overview';
  localStorage.setItem(ACCESS_SUBTAB_KEY, activeAccessSubtab);
}

function switchAccessSubtab(name) {
  const next = normalizeAccessSubtab(name);
  if (activeAccessSubtab !== next) {
    activeAccessSubtab = next;
    localStorage.setItem(ACCESS_SUBTAB_KEY, activeAccessSubtab);
  }
  document.querySelectorAll('#access-subtabs .subtab-btn').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.accessTab === activeAccessSubtab);
  });
  document.querySelectorAll('#tab-access .subtab-pane').forEach(pane => {
    pane.classList.toggle('active', pane.id === `access-pane-${activeAccessSubtab}`);
  });
  renderAccessAdminSummaries();
  if (activeAccessSubtab === 'daemons') renderDaemonsList();
  if (activeAccessSubtab === 'peers') refreshComputerHelpers();
  if (activeAccessSubtab === 'overview' || activeAccessSubtab === 'people') {
    refreshAccessEnrollments({ silent: true }).catch(() => {});
  }
  if (activeAccessSubtab === 'overview') {
    refreshAccessConnectStatus({ silent: true }).catch(() => {});
  }
  if (activeAccessSubtab === 'diagnostics') renderConnectHealthPanel();
}

function switchSettingsSubtab(name) {
  name = normalizeSettingsSubtab(name);
  if (name === 'network') {
    routeTo('access', 'overview');
    return;
  }
  if (activeSettingsSubtab === name) return;
  activeSettingsSubtab = name;
  localStorage.setItem(SETTINGS_SUBTAB_KEY, name);
  document.querySelectorAll('#tab-settings .subtab-btn').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.settingsTab === name);
  });
  document.querySelectorAll('#tab-settings .subtab-pane').forEach(pane => {
    pane.classList.toggle('active', pane.id === `settings-pane-${name}`);
  });
  updateSettingsSaveRow();
  if (typeof ui2SettingsOnSubtabShown === 'function') ui2SettingsOnSubtabShown(name);
}

// Deep link to the Settings → Account API-keys card — the remediation
// unfueled notices point at ("Add API keys").
// Bridged onto window below: the dashboard runs as a module script, so
// inline onclick handlers (the unfueled banner's Add-keys button) and the
// validate-dashboard harness need an explicit global.
function focusSettingsApiKeys() {
  // The API-keys card lives in the Providers & models section.
  routeTo('settings', 'providers');
  requestAnimationFrame(() => {
    const heading = document.getElementById('settings-keys-heading');
    const card = heading?.closest('.ui-card') || heading;
    if (card?.scrollIntoView) card.scrollIntoView({ behavior: 'smooth', block: 'center' });
    const firstEmpty = ['settings-key-anthropic', 'settings-key-openai', 'settings-key-gemini']
      .map(id => document.getElementById(id))
      .find(el => el && !el.value.trim());
    firstEmpty?.focus();
  });
}
window.focusSettingsApiKeys = focusSettingsApiKeys;

// Deep links from signed-out sessions and setup notices share one destination.
// `backendId` (optional) is the daemon's canonical backend id ("codex",
// "claude-code", "kimi") — resolved to the matching sign-in card via
// each provider spec's own `sessionKind` (derive-don't-mirror; the
// signed-out attention state passes `authFailureBackend` through here).
// Unknown/absent ids keep the section-head landing.
function focusSettingsAgentSignin(backendId) {
  routeTo('settings', 'accounts');
  requestAnimationFrame(() => {
    // Resolve inside the rAF: the pane is display:none until switchTab
    // runs, and the cards rebuild on every render.
    if (backendId && typeof AGENT_SIGNIN_PROVIDERS === 'object') {
      const provider = Object.keys(AGENT_SIGNIN_PROVIDERS).find(
        key => AGENT_SIGNIN_PROVIDERS[key]?.sessionKind === backendId,
      );
      const card = document.getElementById(`agent-signin-card-${provider || backendId}`);
      if (card?.scrollIntoView) {
        card.scrollIntoView({ behavior: 'smooth', block: 'start' });
        return;
      }
    }
    const target = document.getElementById('settings-accounts-heading');
    if (target?.scrollIntoView) target.scrollIntoView({ behavior: 'smooth', block: 'start' });
  });
}
window.focusSettingsAgentSignin = focusSettingsAgentSignin;
window.focusVaultAgentSignin = focusSettingsAgentSignin; // Older dashboard integrations.

// Apply the remembered sub-tab on initial render, before anything
// else toggles the default.
function applyInitialSettingsSubtab() {
  document.querySelectorAll('#tab-settings .subtab-btn').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.settingsTab === activeSettingsSubtab);
  });
  document.querySelectorAll('#tab-settings .subtab-pane').forEach(pane => {
    pane.classList.toggle('active', pane.id === `settings-pane-${activeSettingsSubtab}`);
  });
  updateSettingsSaveRow();
}

// The main Save/Reset row only actually saves the Agent sub-tab's
// settings (CU, Presence, Transcription, Recording, Live Audio +
// External Agent). Account has its own "Save Keys" button inside the
// API Keys fieldset; Network applies each daemon immediately on Add;
// Debug is read-only. So we hide the global Save row on every
// sub-tab except Agent to prevent the "I clicked Save and nothing
// happened" confusion.
function updateSettingsSaveRow() {
  const row = document.querySelector('#tab-settings .settings-save-row');
  if (!row) return;
  // The batch-saved /api/settings fields live in the Security, Providers
  // & models, and Presence & voice sections; Autonomy is live-apply and
  // Diagnostics is read-only. Agent sign-ins are immediate.
  const visible = activeSettingsSubtab === 'providers'
    || activeSettingsSubtab === 'presence'
    || activeSettingsSubtab === 'security'
    || activeSettingsSubtab === 'computer';
  row.style.display = visible ? '' : 'none';
}

let initialRouteAppliedFromHash = false;
function applyInitialRouteFromHash() {
  if (initialRouteAppliedFromHash) return;
  initialRouteAppliedFromHash = true;
  applyCurrentRoute();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', applyInitialRouteFromHash, { once: true });
} else {
  applyInitialRouteFromHash();
}
