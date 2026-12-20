function clearSessionWindowPendingActive(sessionId, phase = '') {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const win = sessionWindows.get(sid);
  if (win) {
    win.pendingActiveUntil = 0;
    const current = normalizeSessionPhase(win.phase || 'idle');
    const nextPhase = phase || (current === 'thinking' ? 'idle' : current);
    updateSessionWindow(sid, { phase: nextPhase, ended: false });
  }
  if (sid === resolvePromptTargetSessionId()) {
    const nextPhase = phase || sessionWindows.get(sid)?.phase || 'idle';
    setPhase(nextPhase);
  } else {
    updateSubmitButtonLabel(currentPhase);
    updateStopButtonVisibility(currentPhase);
    updateTaskTargetChip();
  }
}

function shouldKeepSilentExternalSessionActive(sessionId, win = null) {
  const sid = String(sessionId || '').trim();
  if (!sid || sessionWindowIsDetached(sid)) return false;
  const source = externalSourceForSessionWindow(sid, win);
  return !!source && source !== 'intendant';
}

function markSessionWindowPendingActive(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const expiresAt = Date.now() + SESSION_PENDING_ACTIVE_MS;
  const win = ensureSessionWindow(sid, { phase: 'thinking', ended: false });
  if (!win) return;
  win.pendingActiveUntil = expiresAt;
  win.optimisticActiveExpired = false;
  updateSessionWindow(sid, { phase: 'thinking', ended: false });
  if (sid === resolvePromptTargetSessionId()) {
    setPhase('thinking');
  } else {
    updateTaskTargetChip();
  }
  setTimeout(() => {
    const latest = sessionWindows.get(sid);
    if (!latest || latest.pendingActiveUntil !== expiresAt) return;
    if (shouldKeepSilentExternalSessionActive(sid, latest)) {
      // Keep DISPLAYING the window as thinking (silent external runtimes
      // are often mid-turn without log lines), but flag the phase as
      // unconfirmed so the steer/follow-up decision stops trusting it.
      latest.pendingActiveUntil = 0;
      latest.optimisticActiveExpired = true;
      persistSessionWindowState();
      return;
    }
    clearSessionWindowPendingActive(sid);
  }, SESSION_PENDING_ACTIVE_MS + 50);
}

// Last target the chip rendered — lets updateTaskTargetChip tell an
// automatic resolver rebind (pulse it) apart from a repeat render.
let taskTargetChipRenderedTarget = null;

// Composer peer target (RC-C1): when set, the composer sends to a
// FEDERATED peer instead of a local session — a new task via
// delegation ({hostId, sessionId: null}) or a follow-up scoped to one
// of the peer's sessions ({hostId, sessionId}). Any explicit local
// pick clears it (one composer, one target). Validity is re-checked
// on read: a removed peer drops the target instead of stranding the
// composer on a ghost.
let promptTargetPeer = null;

function currentPromptTargetPeer() {
  if (!promptTargetPeer) return null;
  const entry =
    typeof peerEntryForHost === 'function' ? peerEntryForHost(promptTargetPeer.hostId) : null;
  if (!entry) {
    promptTargetPeer = null;
    return null;
  }
  return promptTargetPeer;
}

function setPromptTargetPeer(hostId, sessionId) {
  const entry = typeof peerEntryForHost === 'function' ? peerEntryForHost(hostId) : null;
  if (!entry) return false;
  promptTargetPeer = {
    hostId: entry.host_id,
    sessionId: sessionId ? String(sessionId) : null,
  };
  updateTaskTargetChip();
  return true;
}

function clearPromptTargetPeer(opts) {
  if (!promptTargetPeer) return;
  promptTargetPeer = null;
  if (!opts || !opts.skipChip) updateTaskTargetChip();
}

function updateTaskTargetChip() {
  // A peer target owns the chip while set: the composer routes to the
  // peer daemon, not to any local session window.
  const peerTarget = currentPromptTargetPeer();
  if (peerTarget) {
    const chip = document.getElementById('task-target-chip');
    taskTargetChipRenderedTarget = `peer:${peerTarget.hostId}:${peerTarget.sessionId || ''}`;
    updatePromptTargetSessionHighlight('');
    updateControlFastButtonState();
    if (!chip) return;
    clearSessionBadgeStyle(chip);
    chip.style.display = '';
    chip.classList.add('has-target');
    const entry = peerEntryForHost(peerTarget.hostId);
    const label = document.createElement('span');
    label.className = 'task-target-label';
    label.textContent = 'Target:';
    const badge = document.createElement('span');
    badge.className = 'task-target-session-badge task-target-peer-badge';
    const peerLabel = (entry && (entry.label || entry.host_id)) || peerTarget.hostId;
    badge.textContent = peerTarget.sessionId
      ? `${peerLabel} · ${peerTarget.sessionId.slice(0, 8)}`
      : peerLabel;
    chip.replaceChildren(label, badge);
    const reconnecting = entry && entry.connected === false;
    const title = peerTarget.sessionId
      ? `Sends a follow-up to session ${peerTarget.sessionId} on ${peerLabel} through this daemon's peer grant${reconnecting ? ' — peer link is down, reconnecting' : ''}`
      : `Delegates the task to ${peerLabel} through this daemon's peer grant${reconnecting ? ' — peer link is down, reconnecting' : ''}`;
    chip.title = title;
    chip.setAttribute('aria-label', title);
    chip.classList.toggle('target-reconnecting', Boolean(reconnecting));
    return;
  }
  const chip0 = document.getElementById('task-target-chip');
  if (chip0) chip0.classList.remove('target-reconnecting');
  const sid = resolvePromptTargetSessionId();
  const previousTarget = taskTargetChipRenderedTarget;
  taskTargetChipRenderedTarget = sid;
  updatePromptTargetSessionHighlight(sid);
  schedulePromptTargetLogSessionBadgeRefresh(sid);
  updateControlFastButtonState();
  const chip = document.getElementById('task-target-chip');
  if (!chip) return;
  clearSessionBadgeStyle(chip);
  if (!sid) {
    chip.style.display = 'none';
    chip.classList.remove('has-target');
    chip.replaceChildren();
    chip.title = '';
    chip.removeAttribute('aria-label');
    return;
  }
  chip.style.display = '';
  chip.classList.add('has-target');
  const label = document.createElement('span');
  label.className = 'task-target-label';
  label.textContent = 'Target:';
  const badge = document.createElement('span');
  badge.className = 'task-target-session-badge';
  renderSessionIdentity(badge, sid, { showName: false });
  applySessionBadgeStyle(badge, sid);
  chip.replaceChildren(label, badge);
  const title = `Prompt target: ${sid}`;
  chip.title = title;
  chip.setAttribute('aria-label', title);
  // An explicit pick lands in foreground/current before this runs; a
  // target that differs from those came from the resolver's fallbacks
  // (latest supervised external / single usable window) — pulse the chip
  // so the silent rebind is visible. element.animate keeps this out of
  // the stylesheets; skip the initial render (previousTarget === null).
  if (
    previousTarget !== null &&
    previousTarget !== sid &&
    sid !== explicitForegroundSessionId()
  ) {
    try {
      chip.animate([
        { transform: 'scale(1)', filter: 'brightness(1)' },
        { transform: 'scale(1.12)', filter: 'brightness(1.6)', offset: 0.35 },
        { transform: 'scale(1)', filter: 'brightness(1)' },
      ], { duration: 600, easing: 'ease-in-out' });
    } catch (_) { /* Web Animations unavailable — rebind stays silent */ }
  }
}

function updatePromptTargetSessionHighlight(target = resolvePromptTargetSessionId()) {
  for (const [sid, win] of sessionWindows) {
    win.el.classList.toggle('prompt-target', !!target && sid === target && !win.ended);
  }
}

function schedulePromptTargetLogSessionBadgeRefresh(target = resolvePromptTargetSessionId(), options = {}) {
  const normalizedTarget = String(target || '').trim();
  if (!options.force && !promptTargetLogBadgeRefreshFrame && promptTargetLogBadgeRenderedTarget === normalizedTarget) return;
  promptTargetLogBadgeScheduledTarget = normalizedTarget;
  if (promptTargetLogBadgeRefreshFrame) return;
  promptTargetLogBadgeRefreshFrame = requestAnimationFrame(() => {
    promptTargetLogBadgeRefreshFrame = 0;
    updatePromptTargetLogSessionBadges(promptTargetLogBadgeScheduledTarget);
  });
}

function updatePromptTargetLogSessionBadges(target = resolvePromptTargetSessionId()) {
  const normalizedTarget = String(target || '').trim();
  const previousTarget = promptTargetLogBadgeRenderedTarget === null
    ? ''
    : String(promptTargetLogBadgeRenderedTarget || '').trim();
  if (promptTargetLogBadgeRefreshFrame) {
    cancelAnimationFrame(promptTargetLogBadgeRefreshFrame);
    promptTargetLogBadgeRefreshFrame = 0;
  }
  promptTargetLogBadgeScheduledTarget = normalizedTarget;
  if (previousTarget && previousTarget !== normalizedTarget) {
    updatePromptTargetLogSessionBadgesForSession(previousTarget, normalizedTarget);
  }
  updatePromptTargetLogSessionBadgesForSession(normalizedTarget, normalizedTarget);
  promptTargetLogBadgeRenderedTarget = normalizedTarget;
}

function updatePromptTargetLogSessionBadgesForSession(sessionId, target) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const selector = window.CSS?.escape
    ? `.log-entry[data-session-id="${CSS.escape(sid)}"]`
    : '.log-entry[data-session-id]';
  const apply = entry => {
    if (entry.dataset.sessionId !== sid) return;
    applyPromptTargetLogSessionBadgeState(entry, target);
  };
  document.querySelectorAll(selector).forEach(apply);
  if (concurrentLogDetachedFragment) {
    concurrentLogDetachedFragment.querySelectorAll(selector).forEach(apply);
  }
}

function applyPromptTargetLogSessionBadgeState(entry, target = resolvePromptTargetSessionId()) {
  const sid = String(entry?.dataset?.sessionId || '').trim();
  const highlighted = !!target && sid === target;
  for (const child of entry?.children || []) {
    if (child.classList?.contains('log-session')) {
      child.classList.toggle('prompt-target-log', highlighted);
    }
  }
}

function promptTargetTerminalStatus(meta = {}) {
  const status = String(meta.status || meta.intendantStatus || '').trim().toLowerCase();
  return status === 'abandoned' || status === 'deleted' || status === 'missing';
}

function isPromptTargetSessionUsable(sessionId, options = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid || sid === daemonSessionFullId) return false;
  const win = sessionWindows.get(sid);
  if (!win || win.ended) return false;
  const allowDetached = options.allowDetached !== false;
  if (sessionWindowIsDetached(sid) && !allowDetached) return false;
  const meta = sessionMetadataById.get(sid) || {};
  if (meta.ended || promptTargetTerminalStatus(meta)) return false;
  return true;
}

function isPromptTargetMetadataUsable(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid || sid === daemonSessionFullId) return false;
  const meta = sessionMetadataById.get(sid) || {};
  if (meta.ended || promptTargetTerminalStatus(meta)) return false;
  const source = normalizeAgentId(
    meta.backendSource ||
    meta.backend_source ||
    meta.source ||
    meta.sourceLabel ||
    meta.source_label ||
    ''
  );
  if (!source || source === 'intendant') return false;
  const intendantSessionId = String(
    meta.intendantSessionId ||
    meta.intendant_session_id ||
    ''
  ).trim();
  // Supervision gate: the composer may only auto-target sessions this
  // daemon supervises. Evidence is a session window on this dashboard
  // (daemon lifecycle events or an explicit restore created it) or the
  // wrapper linkage — intendant_session_id is only minted when an
  // intendant session wraps the backend thread (session_catalog's
  // wrapper merge / wrapper index). Catalog-only foreign CLI sessions
  // carry neither and must never steal the prompt target.
  if (!intendantSessionId && !sessionWindows.has(sid)) return false;
  return !intendantSessionId || !daemonSessionFullId || intendantSessionId === daemonSessionFullId;
}

function discardPromptTargetReference(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  if (foregroundSessionFullId === sid) foregroundSessionFullId = '';
  if (currentSessionFullId === sid) currentSessionFullId = '';
}

// Explicit focus only — none of resolvePromptTargetSessionId's routing
// fallbacks: the status-bar gate must never let a "best guess" session
// drive the header chips while the user is looking at a different window.
// Empty when no session window is explicitly focused.
function explicitForegroundSessionId() {
  return String(foregroundSessionFullId || currentSessionFullId || '').trim();
}

function resolvePromptTargetSessionId() {
  for (const sid of [foregroundSessionFullId, currentSessionFullId]) {
    if (!sid) continue;
    if (isPromptTargetSessionUsable(sid)) return sid;
    discardPromptTargetReference(sid);
  }
  const fallback = stationLatestConfigurableExternalSessionId();
  if (isPromptTargetMetadataUsable(fallback)) return fallback;
  const candidates = Array.from(sessionWindows.entries())
    .filter(([id]) => isPromptTargetSessionUsable(id))
    .map(([id]) => id);
  return candidates.length === 1 ? candidates[0] : '';
}

function compactSessionText(value) {
  if (value === null || value === undefined) return '';
  if (value instanceof Element) return compactSessionText(value.textContent || '');
  if (typeof value === 'object') {
    for (const key of ['text', 'content', 'message', 'task', 'title', 'name']) {
      if (typeof value[key] === 'string' && value[key].trim()) return compactSessionText(value[key]);
    }
    return '';
  }
  return String(value || '').replace(/\s+/g, ' ').trim();
}

function compactSessionTextBounded(value, limit = SESSION_TEXT_SIGNATURE_CHAR_LIMIT, options = {}) {
  if (value === null || value === undefined) return '';
  if (value instanceof Element) return compactSessionTextBounded(value.textContent || '', limit, options);
  if (typeof value === 'object') {
    for (const key of ['text', 'content', 'message', 'task', 'title', 'name']) {
      const candidate = value[key];
      if (typeof candidate === 'string' && /\S/.test(candidate)) {
        return compactSessionTextBounded(candidate, limit, options);
      }
    }
    return '';
  }
  const raw = String(value || '');
  const safeLimit = Math.max(0, Number(limit) || 0);
  const truncated = safeLimit > 0 && raw.length > safeLimit;
  const src = truncated ? raw.slice(0, safeLimit) : raw;
  const compact = src.replace(/\s+/g, ' ').trim();
  if (!truncated || options.suffix === false) return compact;
  const suffix = options.signature ? ` [len:${raw.length}]` : `... (${raw.length} chars)`;
  return compact ? `${compact}${suffix}` : suffix.trim();
}

function utf8ByteLength(value) {
  const s = String(value || '');
  let bytes = 0;
  for (let i = 0; i < s.length; i++) {
    const code = s.charCodeAt(i);
    if (code < 0x80) bytes += 1;
    else if (code < 0x800) bytes += 2;
    else if (code >= 0xd800 && code <= 0xdbff && i + 1 < s.length) {
      const next = s.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        i += 1;
      } else {
        bytes += 3;
      }
    } else {
      bytes += 3;
    }
  }
  return bytes;
}

function sessionIdentityParts(sessionId) {
  const sid = String(sessionId || '').trim();
  const meta = sid ? (sessionMetadataById.get(sid) || {}) : {};
  const name = compactSessionText(meta.name || meta.display_name || meta.displayName || meta.thread_name || meta.threadName || meta.title);
  return { sid, shortId: shortSessionId(sid), name };
}

function appendSessionIdentityPart(el, className, text) {
  if (!text) return;
  const part = document.createElement('span');
  part.className = className;
  part.textContent = text;
  el.appendChild(part);
}

function renderSessionIdentity(el, sessionId, options = {}) {
  if (!el) return;
  const { sid, shortId, name } = sessionIdentityParts(sessionId);
  el.replaceChildren();
  if (!sid) {
    el.title = '';
    el.removeAttribute('aria-label');
    return;
  }

  const showName = options.showName !== false && !!name;
  const titleText = showName ? `${name} \u00b7 ${sid}` : sid;
  const prefix = compactSessionText(options.prefix);
  if (prefix) appendSessionIdentityPart(el, 'session-identity-prefix', prefix);

  const shortClass = options.includeFullId
    ? 'session-identity-short session-identity-short-collapsed'
    : 'session-identity-short';
  const appendId = () => {
    appendSessionIdentityPart(el, shortClass, shortId);
    if (options.includeFullId) appendSessionIdentityPart(el, 'session-identity-full', sid);
  };

  if (options.order === 'name-id' && showName) {
    appendSessionIdentityPart(el, 'session-identity-name', name);
    appendSessionIdentityPart(el, 'session-identity-separator', '\u00b7');
    appendId();
  } else {
    appendId();
    if (showName) {
      appendSessionIdentityPart(el, 'session-identity-separator', '\u00b7');
      appendSessionIdentityPart(el, 'session-identity-name', name);
    }
  }

  const title = options.titlePrefix ? `${options.titlePrefix}: ${titleText}` : titleText;
  el.title = title;
  el.setAttribute('aria-label', title);
}

function setSessionWindowPathElement(el, fullValue, compactValue, fallback, titleFallback) {
  if (!el) return;
  const full = compactSessionText(fullValue);
  const compact = compactSessionText(compactValue) || full || fallback;
  el.dataset.fullText = full || '';
  el.dataset.compactText = compact || fallback;
  el.dataset.fallbackText = fallback;
  el.title = full || titleFallback;
}

function refreshSessionWindowPathElement(el, expanded) {
  if (!el) return;
  const full = el.dataset.fullText || '';
  const compact = el.dataset.compactText || '';
  const fallback = el.dataset.fallbackText || 'unknown';
  el.textContent = expanded && full ? full : (compact || full || fallback);
}

function refreshSessionWindowPathLabels(win) {
  if (!win) return;
  // Uniform row discipline (grid redesign): the path line always shows
  // the compact form — full paths live in the tooltips — and the project
  // cell hides when it merely repeats the cwd.
  refreshSessionWindowPathElement(win.project, false);
  refreshSessionWindowPathElement(win.cwd, false);
  if (win.project && win.cwd) {
    // Rendered-text comparison so "unknown · from unknown" collapses too.
    const dup = !!win.project.textContent
      && win.project.textContent === win.cwd.textContent;
    win.project.classList.toggle('path-dup', dup);
  }
}

function refreshSessionIdentityLabels(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const target = resolvePromptTargetSessionId();
  if (sid === target) updateTaskTargetChip();
  const selector = window.CSS?.escape
    ? `.log-entry[data-session-id="${CSS.escape(sid)}"]`
    : '.log-entry[data-session-id]';
  document.querySelectorAll(selector).forEach(entry => {
    if (entry.dataset.sessionId !== sid) return;
    for (const child of entry.children) {
      if (child.classList?.contains('log-session')) {
        renderSessionIdentity(child, sid, { showName: false });
        applyPromptTargetLogSessionBadgeState(entry, target);
      }
    }
  });
}

function compactPathLabel(value, preserveAbsolute = false) {
  const path = compactSessionText(value);
  if (!path) return '';
  const isUnixAbsolute = path.startsWith('/');
  const isWindowsAbsolute = /^[A-Za-z]:[\\/]/.test(path);
  const parts = path.split(/[\\/]+/).filter(Boolean);
  if (preserveAbsolute && isUnixAbsolute) {
    if (parts.length <= 4) return path;
    return `/${parts[0]}/${parts[1]}/.../${parts.slice(-2).join('/')}`;
  }
  if (preserveAbsolute && isWindowsAbsolute) {
    if (parts.length <= 4) return path;
    return `${parts[0]}\\${parts[1]}\\...\\${parts.slice(-2).join('\\')}`;
  }
  if (parts.length >= 2) return parts.slice(-2).join('/');
  return path;
}

function numberOrNull(value) {
  if (value === null || value === undefined || value === '') return null;
  const n = Number(value);
  return Number.isFinite(n) && n >= 0 ? Math.floor(n) : null;
}

function normalizeGoalStatus(value) {
  const raw = String(value || '').trim();
  if (!raw) return 'active';
  if (raw === 'budgetLimited' || raw === 'budget_limited') return 'budget-limited';
  if (raw === 'usageLimited' || raw === 'usage_limited') return 'usage-limited';
  return raw.replace(/_/g, '-').toLowerCase();
}

function normalizeSessionGoal(raw = null) {
  if (raw === null || raw === false) return null;
  const goal = raw && typeof raw === 'object' && raw.goal !== undefined ? raw.goal : raw;
  if (goal === null || goal === false) return null;
  if (!goal || typeof goal !== 'object') return null;
  const objective = compactSessionText(goal.objective || goal.goal || goal.title);
  if (!objective) return null;
  const elapsedSeconds = numberOrNull(
    goal.elapsed_seconds ??
    goal.elapsedSeconds ??
    goal.timeUsedSeconds ??
    goal.time_used_seconds
  );
  return {
    objective,
    status: normalizeGoalStatus(goal.status),
    elapsedSeconds,
    tokensUsed: numberOrNull(goal.tokens_used ?? goal.tokensUsed),
    tokenBudget: numberOrNull(goal.token_budget ?? goal.tokenBudget),
    observedAtMs: Number.isFinite(goal.observedAtMs) ? goal.observedAtMs : performance.now(),
  };
}

function sessionGoalSignature(goal) {
  if (!goal) return '';
  return [
    goal.objective || '',
    goal.status || '',
    goal.elapsedSeconds ?? '',
    goal.tokensUsed ?? '',
    goal.tokenBudget ?? '',
  ].join('\u001f');
}

// Grid-envelope blocks (catalog-row `agenda` + `boot`, grid_envelope.rs):
// served precomputed in the one daemon payload — the SPA validates shape
// and renders, never joins.
function normalizeSessionAgendaEnvelope(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const itemId = compactSessionText(raw.item_id || raw.itemId);
  if (!itemId) return null;
  const out = { itemId };
  const itemTitle = compactSessionText(raw.item_title || raw.itemTitle);
  if (itemTitle) out.itemTitle = itemTitle;
  const occ = raw.occurrence;
  if (occ && typeof occ === 'object') {
    const id = compactSessionText(occ.id);
    if (id) {
      out.occurrence = { id };
      const state = compactSessionText(occ.state);
      if (state) out.occurrence.state = state.toLowerCase();
      // Track AO: lineage role + the served safe-to-stop derivation +
      // the regeneration ordinal + the run's self-report — all daemon
      // truth (grid_envelope.rs); the SPA renders, never re-derives.
      const lineageRole = compactSessionText(occ.lineage_role || occ.lineageRole);
      if (lineageRole === 'tip' || lineageRole === 'superseded') out.occurrence.lineageRole = lineageRole;
      const stop = compactSessionText(occ.stop);
      if (stop === 'kills_live_run' || stop === 'owed_work' || stop === 'settled') out.occurrence.stop = stop;
      const attempt = Number(occ.attempt);
      if (Number.isFinite(attempt) && attempt > 0) out.occurrence.attempt = attempt;
      const att = occ.attestation;
      if (att && typeof att === 'object') {
        const outcome = compactSessionText(att.outcome);
        if (outcome) {
          out.occurrence.attestation = { outcome: outcome.toLowerCase() };
          const note = compactSessionText(att.note);
          if (note) out.occurrence.attestation.note = note;
        }
      }
    }
  }
  const rawRefs = raw.sealed_inputs ?? raw.sealedInputs;
  const sealed = (Array.isArray(rawRefs) ? rawRefs : [])
    .map((ref) => ({
      locator: String(ref?.locator || ''),
      sha256: String(ref?.sha256 || ''),
    }))
    .filter((ref) => ref.sha256);
  if (sealed.length) out.sealedInputs = sealed;
  return out;
}

function normalizeSessionBootEra(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const era = String(raw.era || '').toLowerCase();
  if (era !== 'current' && era !== 'preboot') return null;
  const out = {
    era,
    liveWrapper: raw.live_wrapper === true || raw.liveWrapper === true,
    ghost: raw.ghost === true,
  };
  // The folding row's own id (stamped in sessionWindowMetaFromSession)
  // rides along so resolveSessionWindowBootMeta can tell a writer's own
  // lifecycle update from a dead twin's alias-folded claim.
  const sourceSessionId = compactSessionText(raw.source_session_id || raw.sourceSessionId);
  if (sourceSessionId) out.sourceSessionId = sourceSessionId;
  // Dead rows carry lineage truth (daemon-derived from the shared
  // resume-lineage resolver): whether this row IS the chain's current
  // incarnation, where the chain continued, and the writer's terminal
  // facts — one writer-stamped unit for the fold resolver to arbitrate.
  if (raw.lineage_tip === true || raw.lineageTip === true) out.lineageTip = true;
  else if (raw.lineage_tip === false || raw.lineageTip === false) out.lineageTip = false;
  const terminal = normalizeSessionTerminalFacts(raw.terminal);
  if (terminal) out.terminal = terminal;
  const continuedAs = normalizeSessionContinuedAs(raw.continued_as || raw.continuedAs);
  if (continuedAs) out.continuedAs = continuedAs;
  // Update-abstraction §3 (R4): the drain-map claim rides BESIDE the era
  // vocabulary — a session still FINISHING on a draining co-homed
  // sibling daemon (never a new era value; the strictness above stands).
  const heldBy = normalizeSessionHeldBy(raw.held_by || raw.heldBy);
  if (heldBy) out.heldBy = heldBy;
  return out;
}

// boot.held_by: which draining sibling daemon still RUNS this session,
// on what build (same_build = the daemon's R-A1 stamp compare against
// itself), in what phase, parked until when. Sessions are never moved
// mid-flight — this is display truth plus the composer's routing key.
function normalizeSessionHeldBy(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const port = Number(raw.port);
  if (!Number.isFinite(port) || port <= 0) return null;
  const out = {
    port,
    sameBuild: raw.same_build === true || raw.sameBuild === true,
  };
  const bootId = compactSessionText(raw.boot_id || raw.bootId);
  if (bootId) out.bootId = bootId;
  const phase = compactSessionText(raw.phase);
  if (phase) out.phase = phase;
  const version = raw.version;
  if (version && typeof version === 'object') {
    const gitSha = compactSessionText(version.git_sha || version.gitSha);
    const builtAt = compactSessionText(version.built_at || version.builtAt);
    if (gitSha || builtAt) {
      out.version = {};
      if (gitSha) out.version.gitSha = gitSha;
      if (builtAt) out.version.builtAt = builtAt;
    }
  }
  const park = raw.limit_park || raw.limitPark;
  if (park && typeof park === 'object') {
    const resetsAtEpoch = Number(park.resets_at_epoch ?? park.resetsAtEpoch);
    if (Number.isFinite(resetsAtEpoch) && resetsAtEpoch > 0) {
      out.limitPark = { resetsAtEpoch };
    }
  }
  return out;
}

// The held_by claim behind a session id, from the merged window metadata
// — the composer and the window-action gate share this one lookup.
function sessionWindowHeldBy(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const boot = (sessionMetadataById.get(sid) || {}).boot;
  return boot && boot.heldBy ? boot.heldBy : null;
}

// Dir-local terminal facts served on the row (and lifted into the boot
// block daemon-side): how and when the session ended — summary outcome +
// ended_at verbatim, plus the transcript's freshest error for the
// crash-frozen class that never got a summary.
function normalizeSessionTerminalFacts(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const out = {};
  // Served terminal class ("safeguards_flagged") — the distinct-face key.
  const terminalClass = compactSessionText(raw.class);
  if (terminalClass) out.class = terminalClass;
  const outcome = compactSessionText(raw.outcome);
  if (outcome) out.outcome = outcome;
  const endedAt = compactSessionText(raw.ended_at || raw.endedAt);
  if (endedAt) out.endedAt = endedAt;
  const lastErrorRaw = raw.last_error || raw.lastError;
  if (lastErrorRaw && typeof lastErrorRaw === 'object') {
    const message = compactSessionText(lastErrorRaw.message);
    if (message) {
      const ts = compactSessionText(lastErrorRaw.ts);
      out.lastError = ts ? { ts, message } : { message };
    }
  }
  return Object.keys(out).length > 0 ? out : null;
}

// The successor pointer a dead row serves: where this conversation
// continued (grid/backend ids owner-facing, wrapper ids parenthetical).
function normalizeSessionContinuedAs(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const sessionId = compactSessionText(raw.session_id || raw.sessionId);
  const backendSessionId = compactSessionText(raw.backend_session_id || raw.backendSessionId);
  if (!sessionId && !backendSessionId) return null;
  const out = { live: raw.live === true };
  if (sessionId) out.sessionId = sessionId;
  if (backendSessionId) out.backendSessionId = backendSessionId;
  const source = compactSessionText(raw.source);
  if (source) out.source = source;
  return out;
}

function sessionTerminalFactsSignature(terminal) {
  if (!terminal) return '';
  return [
    terminal.outcome || '',
    terminal.endedAt || '',
    terminal.lastError?.message || '',
  ].join('^');
}

// Terminal honesty (agenda card 01KYR84M4PB8QVBR3Y9X9KG9WM): a dead
// session's window states how and when it ended instead of freezing on
// its last mid-turn render. This is PRESENTATION of daemon-served facts —
// liveness stays event/boot-derived and hydration still never flips
// `ended` (the #637 stop-hide law: phase is not liveness), and the
// keepExternalDetached park survives untouched: the note renders ON the
// parked card rather than replacing it.
function sessionWindowTerminalStatement(sid) {
  const meta = sessionMetadataById.get(sid) || {};
  const boot = meta.boot || null;
  if (boot && boot.liveWrapper) return null;
  const ghost = !!(boot && boot.ghost);
  const status = String(meta.status || '').toLowerCase();
  const failedTerminal = status === 'failed' || status === 'interrupted';
  const terminal = (boot && boot.terminal) || meta.terminal || null;
  // The safeguards class always states itself — including rows the
  // pre-classifier bug journaled as clean completions.
  const safeguardsFlagged = terminal?.class === 'safeguards_flagged';
  // Clean non-ghost completions keep today's look (the Done pill already
  // says it); the note exists for corpses and dishonest-looking ends.
  if (!ghost && !failedTerminal && !safeguardsFlagged) return null;
  const when = terminal?.endedAt || meta.updatedAt || '';
  const lastError = terminal?.lastError?.message || '';
  let text;
  if (safeguardsFlagged) {
    // States the class's whole law: what happened, what will NOT happen
    // (no auto-retry, no model switch), and the owner's remedy.
    text = `Flagged by provider safeguards${when ? ` ${when}` : ''} and ended${lastError ? ` (${lastError})` : ''}. Never auto-retried and never switched to another model — recast the task in a fresh session.`;
  } else if (terminal?.outcome) {
    text = `Ended${when ? ` ${when}` : ''}: ${terminal.outcome}`;
  } else if (status === 'in_progress' || status === 'running') {
    text = `Died mid-turn${when ? ` — last activity ${when}` : ''}${lastError ? ` (${lastError})` : ''}`;
  } else {
    text = `Died without a recorded end${when ? ` — last activity ${when}` : ''}${lastError ? ` (${lastError})` : ''}`;
  }
  return { text, continuedAs: (boot && boot.continuedAs) || null };
}

// The successor's display id under the house id dialect: grid/backend id
// owner-facing, wrapper id parenthetical when both are known and differ.
function sessionWindowContinuationLabel(continuedAs) {
  const backendId = continuedAs?.backendSessionId || '';
  const wrapperId = continuedAs?.sessionId || '';
  const primary = backendId || wrapperId;
  if (!primary) return '';
  const parenthetical = backendId && wrapperId && backendId !== wrapperId
    ? ` (${shortSessionId(wrapperId)})`
    : '';
  return `${shortSessionId(primary)}${parenthetical}`;
}

// The successor's terminal state, joined client-side from ITS OWN card
// metadata in the same served list — the pointer itself is the only
// daemon-derived fact (derive-don't-mirror: no second bookkeeping).
function sessionWindowContinuationStateText(continuedAs) {
  if (!continuedAs) return '';
  if (continuedAs.live) return 'live';
  for (const id of [continuedAs.backendSessionId, continuedAs.sessionId]) {
    if (!id) continue;
    const meta = sessionMetadataById.get(id);
    if (!meta) continue;
    const terminal = (meta.boot && meta.boot.terminal) || meta.terminal || null;
    if (terminal?.outcome) {
      return `ended${terminal.endedAt ? ` ${terminal.endedAt}` : ''} — ${terminal.outcome}`;
    }
    if (meta.status) return meta.status;
  }
  return '';
}

// The pointer affordance contract (agenda card 01KYRN634DYZEXN251N7JJXVY5,
// owner specimen 2026-07-30): never a link with no effect. In the dominant
// live shape a resume shares the backend id, so the pointer's target is
// folded into THIS window — the chip already wears the successor and its
// transcript streams right below the note — and a "continued as
// <own-chip-id>" link goes nowhere the owner can see. That shape renders
// prose (plus a courtesy scroll to the tail); only a target OUTSIDE this
// window renders the link, whose click force-focuses that window. Pure
// (DOM-free) so the QA harness self-test pins both shapes.
function sessionWindowContinuationPlan(continuedAs, sameWindow, stateText) {
  const label = sessionWindowContinuationLabel(continuedAs);
  if (!label) return { kind: 'none', text: '', title: '' };
  const state = String(stateText || '').trim();
  if (sameWindow) {
    return {
      kind: 'here',
      text: state === 'live'
        ? 'this window continues live below'
        : `this window continues below${state ? ` — ${state}` : ''}`,
      title: 'The continuation is this window\'s own transcript — click to scroll to the latest output',
    };
  }
  return {
    kind: 'link',
    text: `continued as ${label}${state ? ` — ${state}` : ''}`,
    title: `Focus the continuation's window — ${label}`,
  };
}

// Is the pointer's target folded into THIS window? True when a target id
// is one of the window's own identities (map key, merged backend/wrapper
// ids) or when the target's row alias-folds into the same card (the
// resume bridge: a shared id in sessionAliasIds). Decided at render time
// against the same alias closure the fold uses — never fold order.
function sessionWindowContinuationTargetIsThisWindow(win, sid, continuedAs) {
  const targets = [continuedAs?.backendSessionId, continuedAs?.sessionId]
    .map(id => String(id || '').trim())
    .filter(Boolean);
  if (!targets.length) return false;
  const own = new Set([String(sid || '').trim()].filter(Boolean));
  const meta = sessionMetadataById.get(String(sid || '').trim()) || {};
  for (const id of [meta.backendSessionId, meta.intendantSessionId]) {
    const value = String(id || '').trim();
    if (value) own.add(value);
  }
  for (const [id, w] of sessionWindows) {
    if (w === win) own.add(id);
  }
  if (targets.some(id => own.has(id))) return true;
  for (const session of Array.isArray(_cachedSessions) ? _cachedSessions : []) {
    const aliases = sessionAliasIds(session);
    if (!aliases.length || !targets.some(id => aliases.includes(id))) continue;
    if (aliases.some(id => own.has(id))) return true;
  }
  return false;
}

function openSessionWindowForContinuation(continuedAs) {
  const targets = [continuedAs?.backendSessionId, continuedAs?.sessionId]
    .map(id => String(id || '').trim())
    .filter(Boolean);
  if (targets.length === 0) return;
  // Prefer the id an existing window is keyed by; else the owner-facing
  // backend id (address-upgraded cards key by it).
  const target = targets.find(id => sessionWindows.has(id)) || targets[0];
  if (!sessionWindows.has(target)) {
    ensureSessionWindow(target, {
      source: continuedAs?.source || 'session',
      phase: 'idle',
      ended: false,
    });
    Promise.resolve(hydrateSessionWindowIfEmpty(target)).catch(() => {});
  }
  // An explicit pointer click must LAND: force past the composer-target
  // focus veto (unforced, a foreign composer target silently swallows
  // the click — the cross-window half of the dead-link card), then bring
  // the window into the viewport.
  if (typeof focusSessionWindowFromLifecycle === 'function') {
    focusSessionWindowFromLifecycle(target, { force: true });
  }
  const targetWin = sessionWindows.get(target);
  if (targetWin?.el?.scrollIntoView) {
    targetWin.el.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }
}

// Renders (or clears) the terminal-note strip on a session window from
// the resolved metadata store. Reached from updateSessionWindow beside
// the ghost-class toggle, so the refresh-rebuild lane states the terminal
// fact before any click ever hydrates the card.
function renderSessionWindowTerminalNote(win, sid) {
  if (!win || !win.el) return;
  const statement = sessionWindowTerminalStatement(sid);
  let note = win.terminalNote || null;
  if (!statement) {
    if (note) {
      note.remove();
      win.terminalNote = null;
    }
    return;
  }
  if (!note || !note.isConnected) {
    note = document.createElement('div');
    note.className = 'session-window-terminal-note';
    if (win.log && win.log.parentNode) {
      win.log.parentNode.insertBefore(note, win.log);
    } else {
      win.el.appendChild(note);
    }
    win.terminalNote = note;
  }
  const stateText = sessionWindowContinuationStateText(statement.continuedAs);
  const sameWindow = sessionWindowContinuationTargetIsThisWindow(win, sid, statement.continuedAs);
  const plan = sessionWindowContinuationPlan(statement.continuedAs, sameWindow, stateText);
  const signature = [statement.text, plan.kind, plan.text, plan.title].join('');
  if (note.dataset.signature === signature) return;
  note.dataset.signature = signature;
  note.textContent = '';
  const fact = document.createElement('span');
  fact.className = 'session-window-terminal-fact';
  fact.textContent = statement.text;
  note.appendChild(fact);
  if (plan.kind === 'link') {
    const link = document.createElement('a');
    link.href = '#';
    link.className = 'session-window-terminal-continued';
    link.textContent = plan.text;
    link.title = plan.title;
    link.addEventListener('click', (e) => {
      e.preventDefault();
      e.stopPropagation();
      openSessionWindowForContinuation(statement.continuedAs);
    });
    note.appendChild(link);
  } else if (plan.kind === 'here') {
    // Prose, not a link: the continuation IS this window's transcript.
    // The click is a courtesy scroll to the live tail (40's follow lane).
    const here = document.createElement('span');
    here.className = 'session-window-terminal-continued-here';
    here.textContent = plan.text;
    here.title = plan.title;
    here.addEventListener('click', (e) => {
      e.stopPropagation();
      if (typeof scrollSessionWindowToBottom === 'function') {
        scrollSessionWindowToBottom(win);
      }
    });
    note.appendChild(here);
  }
}

function normalizeSessionWindowMeta(meta = {}) {
  const out = {};
  const agendaEnvelope = normalizeSessionAgendaEnvelope(meta.agenda);
  if (agendaEnvelope) out.agenda = agendaEnvelope;
  const bootEra = normalizeSessionBootEra(meta.boot);
  if (bootEra) out.boot = bootEra;
  const name = compactSessionText(meta.name || meta.display_name || meta.displayName || meta.thread_name || meta.threadName || meta.title);
  if (name) out.name = name;
  const task = compactSessionText(meta.initial_message || meta.initialMessage || meta.task);
  if (task) out.task = task;
  const project = compactSessionText(meta.project_root || meta.projectRoot || meta.project_dir || meta.projectDir || meta.project);
  if (project) {
    out.projectRoot = project;
    out.projectLabel = compactPathLabel(project, true);
  }
  // Worktree linkage (an OBJECT — branch/path/base) is distinct from the
  // legacy string `worktree` cwd alias some callers pass; only the string
  // form may feed the cwd fallback below.
  const worktreeInfo = normalizeSessionWorktreeInfo(meta.worktree);
  if (worktreeInfo) out.worktree = worktreeInfo;
  const worktreeState = normalizeSessionWorktreeState(meta.worktree_state || meta.worktreeState);
  if (worktreeState) out.worktreeState = worktreeState;
  const worktreeCwdAlias = typeof meta.worktree === 'string' ? meta.worktree : '';
  const cwd = compactSessionText(meta.cwd || meta.workdir || meta.workDir || worktreeCwdAlias || project);
  if (cwd) {
    out.cwd = cwd;
    out.cwdLabel = compactPathLabel(cwd, true);
  }
  const source = compactSessionText(meta.source || meta.source_id || meta.sourceId);
  if (source) out.source = source;
  const status = compactSessionText(meta.status);
  if (status) out.status = status.toLowerCase();
  // Row-level terminal facts survive even when the boot join is absent
  // (non-daemon shapes): the terminal-note renderer falls back to them.
  const terminalFacts = normalizeSessionTerminalFacts(meta.terminal);
  if (terminalFacts) out.terminal = terminalFacts;
  const updatedAt = compactSessionText(meta.updated_at || meta.updatedAt);
  if (updatedAt) out.updatedAt = updatedAt;
  const intendantStatus = compactSessionText(meta.intendant_status || meta.intendantStatus);
  if (intendantStatus) out.intendantStatus = intendantStatus.toLowerCase();
  const sourceLabel = compactSessionText(meta.source_label || meta.sourceLabel);
  if (sourceLabel) out.sourceLabel = sourceLabel;
  const backendSource = compactSessionText(meta.backend_source || meta.backendSource);
  if (backendSource) out.backendSource = backendSource;
  const backendSessionId = compactSessionText(meta.backend_session_id || meta.backendSessionId || meta.thread_id || meta.threadId);
  if (backendSessionId) out.backendSessionId = backendSessionId;
  const intendantSessionId = compactSessionText(meta.intendant_session_id || meta.intendantSessionId);
  if (intendantSessionId) out.intendantSessionId = intendantSessionId;
  const agentCommand = compactSessionText(meta.agent_command || meta.agentCommand || meta.codex_command || meta.codexCommand);
  if (agentCommand) out.agentCommand = agentCommand;
  const claudeAuthMode = compactSessionText(meta.claude_auth_mode || meta.claudeAuthMode);
  if (claudeAuthMode) out.claudeAuthMode = claudeAuthMode;
  const managedMode = String(meta.codex_managed_context || meta.codexManagedContext || '').trim();
  if (managedMode === 'managed' || managedMode === 'vanilla') out.codexManagedContext = managedMode;
  const archiveMode = String(meta.codex_context_archive || meta.codexContextArchive || '').trim();
  if (['summary', 'exact', 'off'].includes(archiveMode)) out.codexContextArchive = archiveMode;
  if (meta.capabilities) out.capabilities = normalizeSessionCapabilities(meta.capabilities);
  if (
    Object.prototype.hasOwnProperty.call(meta, 'goal') ||
    Object.prototype.hasOwnProperty.call(meta, 'session_goal') ||
    Object.prototype.hasOwnProperty.call(meta, 'sessionGoal')
  ) {
    const rawGoal = Object.prototype.hasOwnProperty.call(meta, 'goal')
      ? meta.goal
      : (Object.prototype.hasOwnProperty.call(meta, 'session_goal') ? meta.session_goal : meta.sessionGoal);
    out.goal = normalizeSessionGoal(rawGoal);
  }
  const parentId = compactSessionText(meta.parent_session_id || meta.parentSessionId || meta.parent_id || meta.parentId);
  if (parentId) out.parentId = parentId;
  const relationshipRaw = meta.relationship_kind || meta.relationshipKind || meta.relationship;
  if (relationshipRaw) out.relationshipKind = normalizeSessionRelationshipKind(relationshipRaw);
  const threadSource = compactSessionText(meta.thread_source || meta.threadSource);
  if (threadSource) out.threadSource = threadSource.toLowerCase().replace(/_/g, '-');
  const agentNickname = compactSessionText(meta.agent_nickname || meta.agentNickname);
  if (agentNickname) out.agentNickname = agentNickname;
  const relationshipEphemeral = meta.relationship_ephemeral ?? meta.relationshipEphemeral ?? meta.ephemeral;
  if (relationshipEphemeral !== undefined) out.relationshipEphemeral = !!relationshipEphemeral;
  if (meta.phase) out.phase = meta.phase;
  if (meta.ended !== undefined) out.ended = !!meta.ended;
  return out;
}

// Session worktree linkage from the catalog row / session_meta.json —
// `{branch, path, base_root, base_branch?, base_sha?}` — normalized to a
// compact object, or null when absent/malformed.
function normalizeSessionWorktreeInfo(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const branch = compactSessionText(raw.branch);
  const path = compactSessionText(raw.path);
  if (!branch || !path) return null;
  const info = { branch, path };
  const baseRoot = compactSessionText(raw.base_root || raw.baseRoot);
  if (baseRoot) info.baseRoot = baseRoot;
  const baseBranch = compactSessionText(raw.base_branch || raw.baseBranch);
  if (baseBranch) info.baseBranch = baseBranch;
  const baseSha = compactSessionText(raw.base_sha || raw.baseSha);
  if (baseSha) info.baseSha = baseSha;
  return info;
}

// Served worktree git state (grid envelope `worktree_state`,
// worktree_inventory.rs's serve-time probe): the stranded-work axis —
// dirty / unpushed / ahead — probed daemon-side so it outlives the
// session's own vitals stream. `state` is the honest four-way
// (clean/dirty/missing/unknown); the fact fields ride only when the
// probe answered. The SPA consumes, never re-derives.
function normalizeSessionWorktreeState(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const state = String(raw.state || '').toLowerCase();
  if (!['clean', 'dirty', 'missing', 'unknown'].includes(state)) return null;
  const out = { state };
  if (state === 'clean' || state === 'dirty') {
    out.dirty = raw.dirty === true;
    out.unpushed = raw.unpushed === true;
    const ahead = Number(raw.ahead);
    if (Number.isFinite(ahead) && ahead > 0) out.ahead = ahead;
  }
  const branch = compactSessionText(raw.branch);
  if (branch) out.branch = branch;
  const checkedMs = Number(raw.checked_ms ?? raw.checkedMs);
  if (Number.isFinite(checkedMs) && checkedMs > 0) out.checkedMs = checkedMs;
  return out;
}

function sessionWindowMetadataSignature(meta = {}) {
  return [
    meta.name || '',
    meta.task || '',
    meta.projectRoot || '',
    meta.projectLabel || '',
    meta.cwd || '',
    meta.cwdLabel || '',
    meta.worktree ? `${meta.worktree.branch}${meta.worktree.path}${meta.worktree.baseBranch || ''}` : '',
    // Facts only — checkedMs deliberately excluded so an unchanged tree
    // re-probed every TTL never churns the signature into full renders.
    meta.worktreeState
      ? [meta.worktreeState.state, meta.worktreeState.dirty ? '1' : '0', meta.worktreeState.unpushed ? '1' : '0', meta.worktreeState.ahead || 0, meta.worktreeState.branch || ''].join('|')
      : '',
    meta.source || '',
    meta.sourceLabel || '',
    meta.backendSource || '',
    meta.status || '',
    meta.intendantStatus || '',
    meta.backendSessionId || '',
    meta.intendantSessionId || '',
    meta.agentCommand || '',
    meta.claudeAuthMode || '',
    meta.codexManagedContext || '',
    meta.capabilities?.codexCommand || '',
    meta.capabilities?.codexManagedContext || '',
    meta.capabilities?.codexFastMode === undefined || meta.capabilities?.codexFastMode === null
      ? ''
      : (meta.capabilities.codexFastMode ? 'fast' : 'normal'),
    meta.capabilities?.codexServiceTier || '',
    sessionGoalSignature(meta.goal),
    meta.parentId || '',
    meta.relationshipKind || '',
    meta.threadSource || '',
    meta.agentNickname || '',
    meta.relationshipEphemeral === undefined ? '' : (meta.relationshipEphemeral ? '1' : '0'),
    meta.phase || '',
    meta.ended === undefined ? '' : (meta.ended ? '1' : '0'),
    meta.agenda
      ? [
        meta.agenda.itemId,
        meta.agenda.itemTitle || '',
        meta.agenda.occurrence?.id || '',
        meta.agenda.occurrence?.state || '',
        meta.agenda.occurrence?.lineageRole || '',
        meta.agenda.occurrence?.stop || '',
        meta.agenda.occurrence?.attempt || '',
        meta.agenda.occurrence?.attestation?.outcome || '',
        meta.agenda.occurrence?.attestation?.note || '',
        (meta.agenda.sealedInputs || []).map((ref) => ref.sha256).join(','),
      ].join('|')
      : '',
    meta.boot
      ? `${meta.boot.era}|${meta.boot.liveWrapper ? '1' : '0'}|${meta.boot.ghost ? '1' : '0'}|${meta.boot.sourceSessionId || ''}|${meta.boot.lineageTip === undefined ? '' : (meta.boot.lineageTip ? '1' : '0')}|${meta.boot.continuedAs ? `${meta.boot.continuedAs.sessionId || ''}:${meta.boot.continuedAs.backendSessionId || ''}:${meta.boot.continuedAs.live ? '1' : '0'}` : ''}|${sessionTerminalFactsSignature(meta.boot.terminal)}|${meta.boot.heldBy ? `${meta.boot.heldBy.port}:${meta.boot.heldBy.phase || ''}:${meta.boot.heldBy.sameBuild ? '1' : '0'}:${meta.boot.heldBy.limitPark ? meta.boot.heldBy.limitPark.resetsAtEpoch : ''}` : ''}`
      : '',
    sessionTerminalFactsSignature(meta.terminal),
    meta.updatedAt || '',
  ].join('\u001f');
}

// A backend's card is an alias fold of every wrapper row in its lineage:
// the dead pre-restart twin (ghost:true), a resume-attached or readopted
// live twin (liveWrapper:true), an ended-this-boot successor (era
// current), and older dead generations. Fold order must never decide
// which claim the card wears — the dominance ladder does: a writer's own
// lifecycle update always lands; otherwise live wrapper > current era >
// lineage tip > the rest, and only an equal-or-higher rank replaces the
// standing claim. The live rung keeps a dead twin's ghost bit from
// selling a live session as safe to close (the 2026-07-28 incident); the
// current-era and tip rungs keep two DEAD generations deterministic — the
// chain's newest incarnation states the card's terminal fact whatever
// order the rows folded in (the 2026-07-29 readopt-successor false-ghost
// specimens).
function resolveSessionWindowBootMeta(previous, incoming) {
  if (!previous || !incoming) return incoming || previous || null;
  const sameWriter = !!incoming.sourceSessionId
    && incoming.sourceSessionId === previous.sourceSessionId;
  if (sameWriter) return incoming;
  const rank = claim => (claim.liveWrapper ? 3 : (claim.era === 'current' ? 2 : (claim.lineageTip ? 1 : 0)));
  return rank(incoming) >= rank(previous) ? incoming : previous;
}

function mergeSessionWindowMetadata(sessionId, meta = {}) {
  const sid = String(sessionId || '').trim();
  const normalized = normalizeSessionWindowMeta(meta);
  const previous = sid ? (sessionMetadataById.get(sid) || {}) : {};
  if (normalized.boot && previous.boot) {
    normalized.boot = resolveSessionWindowBootMeta(previous.boot, normalized.boot);
  }
  const merged = Object.keys(normalized).length > 0
    ? { ...previous, ...normalized }
    : previous;
  // The merged signature rides the return value so updateSessionWindow —
  // reached per rendered log line via inferSessionPhaseFromLog — doesn't
  // recompute the ~35-field join a third time per call.
  const previousSignature = sessionWindowMetadataSignature(previous);
  const signature = merged === previous
    ? previousSignature
    : sessionWindowMetadataSignature(merged);
  const changed = previousSignature !== signature;
  if (sid && changed) sessionMetadataById.set(sid, merged);
  return { meta: merged, changed, signature };
}

function currentSessionGoalElapsedSeconds(goal) {
  if (!goal) return null;
  const base = numberOrNull(goal.elapsedSeconds) ?? 0;
  if (goal.status !== 'active' || !Number.isFinite(goal.observedAtMs)) return base;
  return base + Math.max(0, Math.floor((performance.now() - goal.observedAtMs) / 1000));
}

function formatGoalElapsed(seconds) {
  const n = numberOrNull(seconds) ?? 0;
  const days = Math.floor(n / 86400);
  const hours = Math.floor((n % 86400) / 3600);
  const minutes = Math.floor((n % 3600) / 60);
  const secs = n % 60;
  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${minutes}m`;
  if (minutes > 0) return `${minutes}m ${secs}s`;
  return `${secs}s`;
}

function goalStatusClass(status) {
  if (status === 'budget-limited') return 'budget-limited';
  if (status === 'usage-limited') return 'usage-limited';
  if (status === 'complete') return 'complete';
  if (status === 'paused') return 'paused';
  return 'active';
}

function renderSessionWindowGoal(win, goal) {
  if (!win?.goal || !win?.goalText) return false;
  // Write-guards throughout: this runs for EVERY window on the 1 Hz goal
  // ticker, and unconditional textContent/className assignment churns text
  // nodes (and feeds every subtree MutationObserver watching the grid)
  // even when the rendered second hasn't rolled over.
  const setText = (el, prop, value) => { if (el[prop] !== value) el[prop] = value; };
  if (!goal?.objective) {
    setText(win.goal, 'className', 'session-window-goal hidden');
    setText(win.goalText, 'textContent', '');
    setText(win.goal, 'title', '');
    return false;
  }
  const status = normalizeGoalStatus(goal.status);
  const elapsed = formatGoalElapsed(currentSessionGoalElapsedSeconds(goal));
  setText(win.goal, 'className', `session-window-goal ${goalStatusClass(status)}`);
  setText(win.goalText, 'textContent', status === 'active'
    ? `${goal.objective} · ${elapsed}`
    : `${status} · ${goal.objective} · ${elapsed}`);
  const tokenText = goal.tokensUsed !== null && goal.tokensUsed !== undefined
    ? `\nTokens: ${goal.tokensUsed.toLocaleString()}${goal.tokenBudget ? ` / ${goal.tokenBudget.toLocaleString()}` : ''}`
    : (goal.tokenBudget ? `\nBudget: ${goal.tokenBudget.toLocaleString()} tokens` : '');
  setText(win.goal, 'title', `Goal: ${goal.objective}\nStatus: ${status}\nElapsed: ${elapsed}${tokenText}`);
  return status === 'active';
}

// Published-PR chip: latest PR (+ count when several). Hyperlinks ONLY
// when the daemon validated the URL (pr.url present) — an unvalidated
// entry still renders as text, never as a link. One PR keeps the
// zero-friction direct open; several turn the chip into a button that
// opens the published-PR list panel, where every PR is reachable (a
// direct href would only ever reach the newest one).
function renderSessionWindowPr(win, prs) {
  if (!win?.prChip) return;
  wireSessionWindowPrChip(win);
  const chip = win.prChip;
  const list = Array.isArray(prs) ? prs.filter((p) => p && p.number) : [];
  const listMode = list.length > 1;
  if (!listMode) {
    // Single/empty: back to plain-anchor semantics (list mode strips the
    // href and carries button semantics instead).
    delete chip.dataset.prList;
    chip.removeAttribute('role');
    chip.removeAttribute('tabindex');
    chip.removeAttribute('aria-haspopup');
  }
  if (!list.length) {
    chip.className = 'session-window-pr hidden';
    chip.textContent = '';
    chip.removeAttribute('href');
    chip.title = '';
    return;
  }
  const latest = list[list.length - 1];
  chip.className = 'session-window-pr';
  chip.textContent = `PR #${latest.number}${listMode ? ` +${list.length - 1}` : ''}`;
  if (listMode) {
    chip.removeAttribute('href');
    chip.dataset.prList = '1';
    chip.setAttribute('role', 'button');
    chip.setAttribute('tabindex', '0');
    chip.setAttribute('aria-haspopup', 'dialog');
    chip.title = [
      `${list.length} published PRs — click to list`,
      ...list.slice().reverse().map((p) => `${p.repo || p.provider || ''}#${p.number}`),
    ].join('\n');
    return;
  }
  if (latest.url) chip.setAttribute('href', latest.url);
  else chip.removeAttribute('href');
  chip.title = `${latest.repo || latest.provider || ''}#${latest.number}${latest.url ? `\n${latest.url}` : ''}`;
}

// One wiring per chip node (built once with the window; renders only
// mutate attributes). In list mode a click/Enter/Space opens the panel;
// in single-PR mode the native <a> behavior stands untouched.
function wireSessionWindowPrChip(win) {
  const chip = win?.prChip;
  if (!chip || chip.dataset.prWired) return;
  chip.dataset.prWired = '1';
  const open = (event) => {
    if (!chip.dataset.prList) return;
    event.preventDefault();
    event.stopPropagation();
    openSessionPrListPanel(win.sessionId, chip);
  };
  chip.addEventListener('click', open);
  chip.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' || event.key === ' ') open(event);
  });
}

// ── Published-PR list panel: what the chip opens when a session has
// published several PRs. Reuses the vitals explainer host (popover on
// fine pointers, bottom sheet on coarse/narrow) — one overlay system,
// same dismissal grammar. Rows are real <a> elements when the daemon
// validated the URL (native open, long-press/right-click copy); an
// unvalidated entry renders as plain text with the slug — never a link,
// the same posture as the chip itself.
function sessionPublishedPrList(sessionId) {
  const sid = String(sessionId || '').trim();
  const meta = sessionMetadataById.get(sid) || {};
  return Array.isArray(meta.publishedPrs)
    ? meta.publishedPrs.filter((p) => p && p.number)
    : [];
}

function vxPublishedPrRow(pr) {
  const validated = typeof pr.url === 'string' && !!pr.url;
  const row = vxEl(validated ? 'a' : 'div', 'vx-row vx-pr-row');
  if (validated) {
    row.setAttribute('href', pr.url);
    row.target = '_blank';
    row.rel = 'noopener noreferrer';
    // Close on activation; the native navigation proceeds untouched (no
    // preventDefault — target=_blank opens the tab either way).
    row.addEventListener('click', (event) => {
      event.stopPropagation();
      closeVitalsExplainer();
    });
  }
  const line = vxEl('div', 'vx-pr-line');
  line.appendChild(vxEl('span', 'vx-label', `#${pr.number}`));
  const slug = String(pr.repo || pr.provider || '').trim();
  if (slug) line.appendChild(vxEl('span', 'vx-pr-repo', slug));
  // Additive fields: today's wire carries number/repo/provider/url only,
  // but a widened event (state, title) renders without edits here — and
  // is never fetched from the forge by the dashboard.
  const state = String(pr.state || pr.status || '').trim();
  if (state) line.appendChild(vxEl('span', 'vx-pr-state', state));
  row.appendChild(line);
  const title = String(pr.title || '').trim();
  if (title) row.appendChild(vxEl('div', 'vx-desc', title));
  if (!validated) row.appendChild(vxEl('div', 'vx-desc vx-pr-unverified', 'link not verified'));
  return row;
}

function openSessionPrListPanel(sessionId, anchor) {
  const prs = sessionPublishedPrList(sessionId);
  if (!prs.length) return;
  const host = ensureVitalsExplainerHost();
  const panel = host.querySelector('.vx-panel');
  // Same epoch bump as the vitals pane: async enrichers parked by a
  // previous open must not append to this content.
  panel.dataset.vxEpoch = String((Number(panel.dataset.vxEpoch) || 0) + 1);
  panel.setAttribute('aria-label', 'Published pull requests');
  const scroller = vxEl('div', 'vx-scroll');
  // Latest first: the chip names the newest, the list continues from it.
  for (const pr of prs.slice().reverse()) scroller.appendChild(vxPublishedPrRow(pr));
  panel.replaceChildren(vxHeader(`Published PRs (${prs.length})`), scroller);
  host._vxTick = null; // nothing time-derived in this content
  presentVitalsPanel(host, panel, anchor);
}

function applySessionPrPublished(raw = {}) {
  const data = raw?.data && typeof raw.data === 'object' ? raw.data : raw;
  const sid = String(data?.session_id || '').trim();
  const pr = data?.pr;
  if (!sid || !pr || !pr.number) return;
  for (const id of sessionGoalUpdateIds(sid)) {
    const meta = { ...(sessionMetadataById.get(id) || {}) };
    const list = Array.isArray(meta.publishedPrs) ? meta.publishedPrs.slice() : [];
    const idx = list.findIndex((p) => p.repo === pr.repo && p.number === pr.number);
    if (idx >= 0) list[idx] = pr;
    else {
      if (list.length >= 16) list.shift();
      list.push(pr);
    }
    meta.publishedPrs = list;
    sessionMetadataById.set(id, meta);
    if (sessionWindows.has(id)) {
      const win = sessionWindows.get(id);
      win.metadataSignature = '';
      updateSessionWindow(id, meta);
    }
  }
}

function applySessionPrsFromReplayEntries(entries) {
  if (!Array.isArray(entries)) return;
  for (const entry of entries) {
    if (entry?.event !== 'session_pr_published') continue;
    applySessionPrPublished(entry);
  }
}

function renderSessionWindowTier(win) {
  if (!win?.tier) return;
  const sid = win.sessionId || '';
  const ops = sid ? sessionThreadActionOps(sid) : null;
  const supportsFast = Array.isArray(ops) ? ops.includes('fast') : sessionWindowIsCodex(sid, win);
  if (!sid || !supportsFast) {
    win.tier.className = 'session-window-tier hidden';
    win.tier.textContent = '';
    win.tier.title = '';
    return;
  }
  const fastMode = sessionCodexFastMode(sid);
  if (fastMode === null) {
    win.tier.className = 'session-window-tier hidden';
    win.tier.textContent = '';
    win.tier.title = '';
    return;
  }
  win.tier.className = `session-window-tier ${fastMode ? 'fast' : 'normal'}`;
  win.tier.textContent = fastMode ? 'Fast' : 'Normal';
  win.tier.title = sessionCodexServiceTierTitle(sid);
}

function refreshSessionGoalTicker() {
  // Pane gate: session windows live in the Activity tab, so with the tab
  // parked (another tab active, or the page backgrounded) the per-second
  // elapsed-time repaint wrote textContent into a display:none subtree —
  // and every write still runs style invalidation (the `:has()`
  // before-mutation walk). While parked, keep only the schedule math (is
  // any goal still active, so the interval arms/disarms exactly as
  // before) and defer ONE full repaint; flushPaneRenders runs it
  // synchronously on pane re-entry, so the pane never shows stale text.
  if (!paneIsVisible('activity')) {
    let hasActiveGoal = false;
    for (const [sid] of sessionWindows) {
      const goal = (sessionMetadataById.get(sid) || {}).goal || null;
      // Mirrors renderSessionWindowGoal's return value without its DOM
      // writes: active means "has an objective and status active".
      if (goal?.objective && normalizeGoalStatus(goal.status) === 'active') hasActiveGoal = true;
    }
    renderOrDefer('activity', 'session-goal-tick', refreshSessionGoalTicker);
    if (hasActiveGoal && !sessionGoalTicker) {
      sessionGoalTicker = setInterval(refreshSessionGoalTicker, 1000);
    } else if (!hasActiveGoal && sessionGoalTicker) {
      clearInterval(sessionGoalTicker);
      sessionGoalTicker = null;
    }
    return;
  }
  let hasActiveGoal = false;
  for (const [sid, win] of sessionWindows) {
    const goal = (sessionMetadataById.get(sid) || {}).goal || null;
    if (renderSessionWindowGoal(win, goal)) hasActiveGoal = true;
  }
  if (hasActiveGoal && !sessionGoalTicker) {
    sessionGoalTicker = setInterval(refreshSessionGoalTicker, 1000);
  } else if (!hasActiveGoal && sessionGoalTicker) {
    clearInterval(sessionGoalTicker);
    sessionGoalTicker = null;
  }
}

// Arm-only twin for per-window update paths: updateSessionWindow already
// rendered ITS window's goal — re-rendering every other window's goal per
// metadata tick (the old refreshSessionGoalTicker call) was pure waste.
// The 1 s ticker still owns elapsed-time repaints and disarms itself.
function ensureSessionGoalTickerArmed(hasActiveGoal) {
  if (hasActiveGoal && !sessionGoalTicker) {
    sessionGoalTicker = setInterval(refreshSessionGoalTicker, 1000);
  }
}

function sessionGoalUpdateIds(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return [];
  const ids = new Set([sid]);
  const direct = sessionMetadataById.get(sid) || {};
  if (direct.backendSessionId) ids.add(direct.backendSessionId);
  if (direct.intendantSessionId) ids.add(direct.intendantSessionId);
  for (const [id, meta] of sessionMetadataById) {
    if (meta?.backendSessionId === sid || meta?.intendantSessionId === sid) ids.add(id);
  }
  return Array.from(ids);
}

function applySessionGoal(raw = {}) {
  const data = raw?.data && typeof raw.data === 'object' ? raw.data : raw;
  const sid = String(data?.session_id || data?.sessionId || '').trim();
  if (!sid) return;
  const hasGoalField =
    data && (
      Object.prototype.hasOwnProperty.call(data, 'goal') ||
      Object.prototype.hasOwnProperty.call(data, 'session_goal') ||
      Object.prototype.hasOwnProperty.call(data, 'sessionGoal')
    );
  const rawGoal = Object.prototype.hasOwnProperty.call(data, 'goal')
    ? data.goal
    : (Object.prototype.hasOwnProperty.call(data, 'session_goal') ? data.session_goal : data.sessionGoal);
  const goal = hasGoalField ? normalizeSessionGoal(rawGoal) : normalizeSessionGoal(data);
  for (const id of sessionGoalUpdateIds(sid)) {
    const meta = { ...(sessionMetadataById.get(id) || {}), goal };
    sessionMetadataById.set(id, meta);
    if (sessionWindows.has(id)) {
      const win = sessionWindows.get(id);
      win.metadataSignature = '';
      updateSessionWindow(id, meta);
    }
  }
  refreshSessionGoalTicker();
}

function applySessionGoalsFromReplayEntries(entries) {
  if (!Array.isArray(entries)) return;
  for (const entry of entries) {
    if (entry?.event !== 'session_goal') continue;
    applySessionGoal(entry);
  }
}

// ── Session vitals (git / cache / limits / worktree — the statusline port)
//
// VITALS_SYMBOLS is THE catalog: every vitals surface — session-window
// header chips, the Focus rail tooltips, the tap-to-explain popovers, the
// glossary sheet — derives its glyph, label, plain-language explanation,
// severity, and action from this one map ("derive, don't mirror"). Never
// hand-write a vitals sentence anywhere else. Explanations are written
// for the least technical reader first: say what the symbol MEANS for
// them, never how it is computed. Chips are real <button>s — the header's
// collapse-on-click guard exempts buttons, and they get keyboard and
// screen-reader semantics for free. The wire fields consumed between the
// markers are pinned by
// session_vitals.rs::vitals_symbol_catalog_covers_wire_fields.
// VITALS_SYMBOLS_BEGIN
const VITALS_SEVERITY_RANK = { '': 0, ok: 0, warn: 1, crit: 2 };

function vitalsLimitLabelLong(label) {
  if (label === '5h') return '5-hour';
  if (label === '7d') return '7-day';
  // Claude's own product wording: the overage window is the paid "extra
  // usage" allowance, and naming it a variant of "7-day" is what made
  // two distinct gauges read as one chip rendered twice.
  if (label === '7d-overage') return '7-day extra usage';
  // Unknown window names arrive as raw provider vocabulary — keep every
  // word (the pane owns the full name), just soften the wire spelling.
  return String(label || '').replace(/_/g, ' ').trim();
}

// Compact chip form of a window's credential-era account label. The
// daemon sends `account` while MORE than one credential era is live for
// the backend (single-account steady state stays suffix-free), and
// always alongside `accountPrior` — a superseded era's numbers never
// arrive unlabeled — so presence alone means "label this chip apart".
// Emails compress to their local part — the pane and tooltips keep the
// full label.
function vitalsLimitAccountShort(account) {
  const raw = String(account || '').trim();
  if (!raw) return '';
  const at = raw.indexOf('@');
  const short = at > 0 ? raw.slice(0, at) : raw;
  return short.length > 14 ? `${short.slice(0, 13)}…` : short;
}

// The tap-to-explain sentence for a superseded-era window ("still ‹acct›"
// chips): why an old sign-in's numbers are still on screen, and what
// makes them go away. One sentence, shared by the live and reset-passed
// explain paths.
function vitalsLimitPriorAccountLine(account) {
  return `This window belongs to the “${account}” sign-in. The daemon has since signed into a different account, but this agent's backend still runs under “${account}” — it reads the new credentials when its process next starts.`;
}

// Compact chip form of a limit-window label. Known labels pass through;
// unknown provider vocabulary ("seven day overage included",
// "seven_day_overage_included") compresses to chip grammar: abbreviate a
// leading "<number> <period>" pair (seven day → 7d), drop filler words,
// hyphenate the rest — "7d-overage". Compression only, never truncation:
// the full name stays available in the pane (vitalsLimitLabelLong).
function vitalsLimitLabelShort(label) {
  const raw = String(label || '').trim();
  // The 7-day overage window: "extra", never "-overage" — beside the base
  // "7d" chip the shared prefix + hyphen chain read as a duplicate.
  if (raw === '7d-overage') return '7d extra';
  // Already-compact daemon labels ("5h", "7d", "30d", "1w").
  if (/^\d+\s*(mo|[smhdw])$/i.test(raw)) return raw.replace(/\s+/g, '');
  const NUMBER_WORDS = {
    one: 1, two: 2, three: 3, four: 4, five: 5, six: 6, seven: 7,
    eight: 8, nine: 9, ten: 10, twelve: 12, fifteen: 15, twenty: 20,
    thirty: 30, sixty: 60, ninety: 90,
  };
  const PERIOD_WORDS = {
    second: 's', seconds: 's', sec: 's', secs: 's',
    minute: 'm', minutes: 'm', min: 'm', mins: 'm',
    hour: 'h', hours: 'h', hr: 'h', hrs: 'h',
    day: 'd', days: 'd',
    week: 'w', weeks: 'w', wk: 'w',
    month: 'mo', months: 'mo',
  };
  const FILLER_WORDS = new Set(['included', 'include', 'window', 'limit', 'limits', 'rate', 'the', 'a', 'an', 'of']);
  const words = raw.toLowerCase().split(/[\s_-]+/).filter(Boolean);
  const out = [];
  let i = 0;
  if (words.length >= 2) {
    const n = Object.prototype.hasOwnProperty.call(NUMBER_WORDS, words[0])
      ? NUMBER_WORDS[words[0]]
      : (/^\d+$/.test(words[0]) ? Number(words[0]) : null);
    const period = PERIOD_WORDS[words[1]];
    if (n !== null && period) {
      out.push(`${n}${period}`);
      i = 2;
    }
  }
  for (; i < words.length; i++) {
    if (!FILLER_WORDS.has(words[i])) out.push(words[i]);
  }
  return out.join('-') || raw;
}

// Live activity — the honest "is the model actually doing something right
// now" signal. Raw state + epochs arrive on the wire (the vitals
// `activity` section: state, sinceEpoch, lastStreamByteEpoch,
// stalledAfterSeconds, resetsAtEpoch); elapsed and quiet tick
// client-side, and the `stalled` state is DERIVED here with the same rule
// the daemon's state machine exposes: a state that promises a live byte
// stream (stalledAfterSeconds present) quiet past its threshold. States
// without that promise — tool runs, backends that don't stream reasoning
// — never claim stalled: honest silence over a fake alarm. (Reasoning
// effort is a session-config fact — the vitals `config` section — not an
// activity claim.)
function deriveSessionActivity(activity, nowSec = Date.now() / 1000) {
  if (!activity || typeof activity !== 'object') return null;
  const state = String(activity.state || 'idle').trim();
  const since = Number(activity.sinceEpoch) || 0;
  // The classified backend auth failure (wire `authFailure` +
  // `authFailureBackend`): the daemon publishes the ONE named honest
  // state ("Codex is signed out — sign in under Settings → Agent accounts") when the
  // backend's own failure lines are auth-shaped, and the hub's sticky
  // fold clears it only once the backend demonstrably streams again —
  // so whenever the field is present, `signed-out` outranks the quiet
  // state it rides (idle, stalled, awaiting-api): those are the storm's
  // phases, not the story.
  const authFailure = String(activity.authFailure || '').trim();
  if (authFailure) {
    return {
      state: 'signed-out',
      rawState: state,
      elapsed: since ? Math.max(0, nowSec - since) : 0,
      quiet: 0,
      hasHeartbeat: false,
      resetsAtEpoch: 0,
      backgroundTasks: [],
      diedTasks: [],
      diedCause: '',
      authFailure,
      authBackend: String(activity.authFailureBackend || '').trim(),
    };
  }
  // Background tasks that DIED with a backend restart (wire
  // `diedBackgroundTasks` + `diedTasksCause`): the daemon publishes them
  // on an honest `idle` (nothing is running), and the dashboard derives
  // the attention presentation — like `stalled`, a display state the
  // producer never sends. Non-idle states ignore the fields: a working
  // session has already resolved the attention.
  const diedTasks = Array.isArray(activity.diedBackgroundTasks)
    ? activity.diedBackgroundTasks.map((t) => String(t || '').trim()).filter(Boolean)
    : [];
  if (!state || state === 'idle') {
    if (!diedTasks.length) return null;
    return {
      state: 'died-tasks',
      rawState: state,
      elapsed: since ? Math.max(0, nowSec - since) : 0,
      quiet: 0,
      hasHeartbeat: false,
      resetsAtEpoch: 0,
      backgroundTasks: [],
      diedTasks,
      diedCause: String(activity.diedTasksCause || '').trim() || 'a backend restart',
      authFailure: '',
      authBackend: '',
    };
  }
  const lastByte = Number(activity.lastStreamByteEpoch) || 0;
  const threshold = Number(activity.stalledAfterSeconds) || 0;
  const quiet = lastByte ? Math.max(0, nowSec - lastByte) : 0;
  const stalled = threshold > 0 && state !== 'rate-limited' && quiet > threshold;
  return {
    state: stalled ? 'stalled' : state,
    rawState: state,
    elapsed: since ? Math.max(0, nowSec - since) : 0,
    quiet,
    hasHeartbeat: threshold > 0,
    resetsAtEpoch: Number(activity.resetsAtEpoch) || 0,
    // Short descriptions of wire-announced background tasks still running
    // (grounds the parked-on-tasks claim; may ride any state). No
    // threshold accompanies parked, so it never derives to stalled —
    // waiting on a long task in honest silence is the whole point.
    backgroundTasks: Array.isArray(activity.backgroundTasks)
      ? activity.backgroundTasks.map((t) => String(t || '').trim()).filter(Boolean)
      : [],
    diedTasks: [],
    diedCause: '',
    authFailure: '',
    authBackend: '',
  };
}

// Raw wire activity for a session, for consumers that need the section
// itself (steer gating, the status pill) rather than a chip model.
function sessionWireActivity(sessionId) {
  const meta = sessionMetadataById.get(String(sessionId || '').trim()) || {};
  const activity = meta.vitals && typeof meta.vitals === 'object' ? meta.vitals.activity : null;
  return activity && typeof activity === 'object' ? activity : null;
}

// Configured reasoning effort from the session-facts section (wire
// `config.effort`) — decorates the status pill's "Thinking" label.
function sessionConfigEffort(sessionId) {
  const meta = sessionMetadataById.get(String(sessionId || '').trim()) || {};
  const config = meta.vitals && typeof meta.vitals === 'object' ? meta.vitals.config : null;
  return config && typeof config === 'object' ? String(config.effort || '').trim() : '';
}

const ACTIVITY_STATE_LABELS = {
  reasoning: 'Thinking',
  responding: 'Responding',
  'tool-running': 'Running tools',
  'awaiting-api': 'Awaiting model',
  'parked-on-tasks': 'Parked',
  'rate-limited': 'Rate-limited',
  stalled: 'Stalled',
  'died-tasks': 'Task died',
  'signed-out': 'Signed out',
};

// Status-pill label for a parked session: plain words, with the count the
// wire vouches for — and ONLY what it vouches for: a parked claim whose
// task list is empty (a stale marker whose tasks the registry no longer
// knows) renders nothing rather than inventing "1 task" (the
// post-respawn unknown-task latch).
function sessionParkedPillLabel(act) {
  if (!act || act.state !== 'parked-on-tasks') return '';
  const n = (act.backgroundTasks || []).length;
  if (!n) return '';
  return `Parked · ${n} task${n === 1 ? '' : 's'}`;
}

// Status-pill label for the died-with-restart attention state: the wait
// is over and an owner decision is pending, so the pill says so instead
// of "Parked" or a bare "Idle".
function sessionDiedTasksPillLabel(act) {
  if (!act || act.state !== 'died-tasks') return '';
  const n = (act.diedTasks || []).length;
  return n === 1 ? 'Task died with restart' : `${n} tasks died with restart`;
}

// Status-pill label for the classified auth-failure attention state: the
// backend is signed out and the remedy is one tap away on the activity
// chip — the pill names the problem instead of a bare "Idle".
function sessionSignedOutPillLabel(act) {
  if (!act || act.state !== 'signed-out') return '';
  return 'Signed out';
}

function formatActivityElapsed(seconds) {
  const s = Math.max(0, Math.round(Number(seconds) || 0));
  if (s >= 3600) return `${Math.floor(s / 3600)}h${String(Math.floor((s % 3600) / 60)).padStart(2, '0')}m`;
  if (s >= 60) return `${Math.floor(s / 60)}m${String(s % 60).padStart(2, '0')}s`;
  return `${s}s`;
}

// Plain-language copy for the backend-agnostic permission display kinds
// (wire `config.permissionKind` — computed once daemon-side from each
// backend's raw mode by the intendant-core vitals catalog; pinned both
// ways by vitals_symbol_catalog_covers_wire_fields). The raw mode is
// always one tap away in the explainer — never hidden, never replaced.
// `tone: 'warn'` is a cosmetic tint (a chosen configuration, not a
// failure): it never elevates the chip or colors the health dot.
// Kinds: bypass, auto-edits, auto-safe, auto-sandboxed, ask, deny-asks,
// read-only, plan, autonomy (native — label from UI2_AUTONOMY_TAGS).
const PERMISSION_KIND_COPY = {
  bypass: {
    label: 'Acts without asking',
    tone: 'warn',
    lines: ['This agent can edit files and run commands without asking first.'],
  },
  'auto-edits': {
    label: 'Auto-accepts edits',
    lines: ['File edits apply without asking; commands still ask for approval.'],
  },
  'auto-safe': {
    label: 'Auto-approves safe actions',
    lines: ['Actions judged safe run without asking; riskier ones still ask.'],
  },
  'auto-sandboxed': {
    label: 'Works alone in its sandbox',
    lines: ['Edits files and runs commands inside its own workspace without asking; asks before reaching outside it.'],
  },
  ask: {
    label: 'Asks before acting',
    lines: ['Commands and file changes wait for your approval.'],
  },
  'deny-asks': {
    label: 'Never asks — declines instead',
    lines: ['Anything that would need an approval is declined automatically instead of asking you.'],
  },
  'read-only': {
    label: 'Read-only',
    lines: ['Reads the project but asks before changing anything.'],
  },
  plan: {
    label: 'Plan mode',
    lines: ['Researching and planning only — no edits or commands until a plan is approved.'],
  },
};

// Resolve a permission kind + raw mode into display copy. `autonomy` is
// the native backend: the label reuses the sidebar's autonomy vocabulary
// ("Medium · review commands"), and the ungated Full level gets the same
// quiet warning tint as bypass. Unknown kinds show the raw mode verbatim
// — honest passthrough, never a guessed plain-language claim.
function permissionDisplay(kind, mode) {
  if (kind === 'autonomy') {
    const tag = UI2_AUTONOMY_TAGS[mode] || '';
    return {
      label: tag ? `${mode} · ${tag}` : mode,
      tone: mode === 'Full' ? 'warn' : '',
      lines: [
        tag
          ? `Intendant's autonomy level for this session is ${mode} — ${tag}.`
          : `Intendant's autonomy level for this session is ${mode}.`,
        mode === 'Full'
          ? 'This agent can edit files and run commands without asking first.'
          : 'The autonomy level decides which actions need your approval.',
      ],
    };
  }
  const copy = PERMISSION_KIND_COPY[kind];
  if (copy) return { label: copy.label, tone: copy.tone || '', lines: copy.lines };
  return {
    label: mode,
    tone: '',
    lines: [`This agent reports permission mode “${mode}” — a mode this dashboard doesn't have plain words for yet.`],
  };
}

// Display compression for model ids in chip grammar: drop a vendor
// prefix and a trailing release date ("claude-sonnet-4-5-20250929" →
// "sonnet-4-5"). Compression only, never truncation — the pane and the
// explainer always carry the full id.
function vitalsModelShortName(model) {
  const raw = String(model || '').trim();
  if (!raw) return '';
  let short = raw.replace(/^claude-/, '').replace(/-\d{8}$/, '');
  return short || raw;
}

// ── Monoline icon set for the header fact line (grid redesign) ─────────
// 24×24 stroke paths in the nav-icon language (20-shell.html): stroke
// currentColor, fill none, round caps/joins — sizing and stroke width
// come from CSS (.vit-icon). Static trusted markup only; dynamic text
// never rides through these strings.
const VITALS_ICON_PATHS = {
  clock: '<circle cx="12" cy="12" r="8.2"/><path d="M12 7.8V12l3.2 1.9"/>',
  hexagon: '<path d="M12 3l7.4 4.3v8.4L12 20l-7.4-4.3V7.7Z"/>',
  shield: '<path d="M12 3.5 19 6v5.2c0 4.6-3 7.6-7 9.3-4-1.7-7-4.7-7-9.3V6Z"/>',
  bolt: '<path d="M13 3 5 13.5h5.5L10 21l8-10.5h-5.5Z"/>',
  updown: '<path d="M8 18V6.5"/><path d="M4.8 9.7 8 6.5l3.2 3.2"/><path d="M16 6v11.5"/><path d="M12.8 14.3 16 17.5l3.2-3.2"/>',
  check: '<path d="M4.5 12.5l5 5L19.5 7.5"/>',
  triangle: '<path d="M12 3 22 20H2Z"/><path d="M12 10v4.5"/><path d="M12 17.5v.5"/>',
  push: '<path d="M12 19V7"/><path d="M7.5 11.5 12 7l4.5 4.5"/><path d="M6 3.5h12"/>',
  gauge: '<path d="M4.5 15.5a8 8 0 1 1 15 0"/><path d="M12 15l4-4.4"/>',
  // The gauge with a "+" riding its top-right shoulder: the 7-day
  // overage ("extra usage") window — visibly a sibling of the base
  // gauge, never its pixel-identical twin.
  'gauge-plus': '<path d="M4.5 15.5a8 8 0 1 1 15 0"/><path d="M12 15l4-4.4"/><path d="M18.5 3.5v5"/><path d="M16 6h5"/>',
  branch: '<path d="M6 4v11"/><circle cx="6" cy="19" r="2.4"/><circle cx="18" cy="6" r="2.4"/><path d="M18 8.4v2.2a4 4 0 0 1-4 4H10"/>',
  folder: '<rect x="4" y="4" width="12" height="12" rx="2.5"/><path d="M20 9v8.5A2.5 2.5 0 0 1 17.5 20H9"/>',
  pencil: '<path d="M14.5 5.5l4 4"/><path d="M4 20l1-4.5L15.5 5a2.12 2.12 0 0 1 3 3L8 18.5Z"/>',
  spark: '<path d="M12 4l1.7 4.3L18 10l-4.3 1.7L12 16l-1.7-4.3L6 10l4.3-1.7Z"/><path d="M18.5 15.5l.9 2.1 2.1.9-2.1.9-.9 2.1-.9-2.1-2.1-.9 2.1-.9Z"/>',
  lines: '<path d="M5 7h14"/><path d="M5 12h14"/><path d="M5 17h9"/>',
  terminal: '<path d="M5 8l4 4-4 4"/><path d="M12 16h7"/>',
  pause: '<path d="M9 5.5v13"/><path d="M15 5.5v13"/>',
  slash: '<circle cx="12" cy="12" r="8.2"/><path d="M6.5 6.5l11 11"/>',
  dots: '<circle cx="5.5" cy="12" r="1.4"/><circle cx="12" cy="12" r="1.4"/><circle cx="18.5" cy="12" r="1.4"/>',
  hierarchy: '<circle cx="12" cy="5.8" r="2.3"/><circle cx="6.2" cy="18.2" r="2.3"/><circle cx="17.8" cy="18.2" r="2.3"/><path d="M12 8.1v3.4"/><path d="M6.2 15.9v-1.4a3 3 0 0 1 3-3h5.6a3 3 0 0 1 3 3v1.4"/>',
};

function vitalsIconSvg(iconId) {
  const path = VITALS_ICON_PATHS[iconId];
  if (!path) return '';
  return `<svg class="vit-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">${path}</svg>`;
}

// The fact-line text is the chip text minus its leading glyph — the
// monoline icon replaces the glyph, everything else (grammar, counts,
// countdowns) stays byte-identical with the legacy chip string that the
// Focus rail and Station rows keep consuming.
const VITALS_CHIP_GLYPH_PREFIX =
  /^(?:[\u{1F9E0}\u{1F5D2}\u{1F527}\u{1F6E1}]️?|[⏸⚠⛔⬡⧉⎇●⇡⚡⏳✗✓▮⋯])️?\s*/u;
function vitalsChipFactTextFromChip(text) {
  return String(text || '').replace(VITALS_CHIP_GLYPH_PREFIX, '').trim();
}

// Recovered-provenance caveat (instant vitals hydration): a chip whose
// value was hydrated from the session's on-disk records — the
// `modelRecoveredAtEpoch` / `permissionRecoveredAtEpoch` /
// `recoveredAtEpoch` stamps — says so in its explainer instead of
// passing disk state off as a live report. The stamp is the source
// record's epoch; the daemon clears it on every live fold, so the chip
// renders normally (no extra glyph) and the caveat disappears the
// moment the backend speaks.
function vitalsRecoveredCaveat(recoveredAtEpoch) {
  const epoch = Number(recoveredAtEpoch);
  if (!Number.isFinite(epoch) || epoch <= 0) return '';
  const wall = formatLimitResetWallClock(epoch);
  return `From the session log as of ${wall || 'an earlier run'} — live values arrive with the next turn.`;
}

const VITALS_SYMBOLS = {
  health: {
    label: 'Session health',
    priority: 100,
    chip: () => '',
    // The verdict NAMES its culprits in plain words (derived from each
    // attention symbol's `brief`, the same severity computation that
    // colors the dot) — never just "the highlighted symbols say what",
    // which strands the reader when a tight header hid the chip.
    explain: (v) => {
      const culprits = Array.isArray(v.culprits) ? v.culprits : [];
      if (v.severity === 'crit' || v.severity === 'warn') {
        const lead = v.severity === 'crit'
          ? 'Something needs your attention:'
          : 'Worth a look soon:';
        if (!culprits.length) return [lead.replace(':', '.')];
        return [lead, ...culprits];
      }
      return ['Everything looks good.', 'Tap any symbol to learn what it tracks.'];
    },
  },
  activity: {
    label: 'Model activity',
    priority: 95,
    quiet: 'The model is idle — no turn is running right now.',
    icon: (v) => ({
      reasoning: 'spark',
      responding: 'lines',
      'tool-running': 'terminal',
      'awaiting-api': 'dots',
      'parked-on-tasks': 'pause',
      stalled: 'clock',
      'rate-limited': 'slash',
      'died-tasks': 'triangle',
      'signed-out': 'triangle',
    }[v.state] || 'clock'),
    chip: (v) => {
      if (v.state === 'reasoning') return `🧠 Thinking${v.effort ? ` · ${v.effort}` : ''} · ${v.elapsedText}`;
      if (v.state === 'responding') return `🗒 Responding · ${v.elapsedText}`;
      if (v.state === 'tool-running') return `🔧 Running tools · ${v.elapsedText}`;
      if (v.state === 'awaiting-api') return `⋯ Awaiting model · ${v.elapsedText}`;
      if (v.state === 'parked-on-tasks') return `⏸ Parked · ${v.bgCount} task${v.bgCount === 1 ? '' : 's'} · ${v.elapsedText}`;
      if (v.state === 'stalled') return `⚠ Stalled · quiet ${v.quietText}`;
      if (v.state === 'rate-limited') return `⛔ Rate-limited${v.reset ? ` · resets in ${v.reset}` : ''}`;
      if (v.state === 'died-tasks') {
        return v.diedCount === 1
          ? `⚠ Task died · ${v.diedCause}`
          : `⚠ ${v.diedCount} tasks died · ${v.diedCause}`;
      }
      if (v.state === 'signed-out') return '⚠ Signed out';
      return `${ACTIVITY_STATE_LABELS[v.state] || v.state} · ${v.elapsedText}`;
    },
    explain: (v) => {
      if (v.state === 'reasoning') {
        const lines = [
          v.hasHeartbeat
            ? `The model is thinking right now — its reasoning has been streaming live for ${v.elapsedText}.`
            : `The model reports a thinking step in progress (${v.elapsedText} so far). This backend doesn't stream reasoning live, so quiet stretches are normal.`,
        ];
        if (v.effort) lines.push(`Reasoning effort is configured to “${v.effort}” — a setting, not a measurement.`);
        return lines;
      }
      if (v.state === 'responding') {
        return [`The model is writing its answer right now (${v.elapsedText} into this part).`];
      }
      if (v.state === 'tool-running') {
        return [
          `The model handed work to a tool — a command, file edit, or similar — ${v.elapsedText} ago and is waiting for its result.`,
          'Quiet stretches are normal here: some commands simply run long.',
        ];
      }
      if (v.state === 'awaiting-api') {
        return [`A request is with the model provider and no reply has arrived yet (${v.elapsedText}).`];
      }
      if (v.state === 'parked-on-tasks') {
        const lines = [
          v.bgCount === 1
            ? `The last round finished, but a background task the agent started is still running (parked ${v.elapsedText} ago):`
            : `The last round finished, but ${v.bgCount} background tasks the agent started are still running (parked ${v.elapsedText} ago):`,
        ];
        for (const task of v.bgTasks || []) lines.push(`• ${task}`);
        lines.push('Nothing is needed from you — the session wakes itself when a task finishes, and it is truly idle only once they are done.');
        return lines;
      }
      if (v.state === 'stalled') {
        return [
          `Nothing has arrived from the model for ${v.quietText}, on a connection that normally streams continuously.`,
          'That usually means a slow or stuck connection, or the provider backing off. It often recovers on its own; if it persists, interrupting the turn is safe.',
        ];
      }
      if (v.state === 'rate-limited') {
        return [
          `The provider is holding this session's requests because a usage allowance ran out${v.reset ? ` — it reopens in ~${v.reset}` : ''}.`,
          'Nothing is broken: the session continues on its own once the window resets.',
        ];
      }
      if (v.state === 'died-tasks') {
        const n = v.diedCount;
        const lines = [
          n === 1
            ? `This session was parked waiting on a background task, but the backend restarted (${v.diedCause}) and the task died with it — the wait was never going to end:`
            : `This session was parked waiting on ${n} background tasks, but the backend restarted (${v.diedCause}) and they died with it — the wait was never going to end:`,
        ];
        for (const task of v.diedTasks || []) lines.push(`• ${task}`);
        lines.push(
          n === 1
            ? 'Nothing was re-run automatically (commands are not known safe to repeat). Use “Ask the session to re-run it” below if the work still needs it, or ignore this if it doesn’t.'
            : 'Nothing was re-run automatically (commands are not known safe to repeat). Use “Ask the session to re-run them” below if the work still needs them, or ignore this if it doesn’t.'
        );
        return lines;
      }
      if (v.state === 'signed-out') {
        if (v.authBackend === 'agy') return ['Run agy on the daemon host to sign in to Antigravity, then resume the session.'];
        return [
          v.authFailure || 'This agent’s backend is signed out — sign in under Settings → Agent accounts.',
          'The raw failure lines are in the session log; nothing will work until the account is signed in again (or its vault lease renewed).',
        ];
      }
      return [`The model reports “${v.state}”.`];
    },
    // Short attention phrase for the health verdict's culprit list —
    // only the states that elevate the chip produce one.
    brief: (v) => {
      if (v.state === 'rate-limited') return `Rate-limited${v.reset ? ` — resets in ~${v.reset}` : ''}`;
      if (v.state === 'stalled') return `Model stalled — nothing received for ${v.quietText}`;
      if (v.state === 'died-tasks') {
        return v.diedCount === 1
          ? `A background task died with ${v.diedCause} — re-run is one tap away`
          : `${v.diedCount} background tasks died with ${v.diedCause} — re-run is one tap away`;
      }
      if (v.state === 'signed-out' && v.authBackend === 'agy') return 'Run agy on the daemon host to sign in';
      if (v.state === 'signed-out') return v.authFailure || 'Backend signed out — sign in under Settings → Agent accounts';
      return '';
    },
    // The one-tap re-run: an OWNER action that asks the session (a
    // normal follow-up through the existing lane) — the daemon never
    // re-executes a died command itself. The signed-out state's one tap
    // routes to the Settings sign-in card instead (the classified remedy).
    action: (v, sessionId) => {
      if (v.state === 'signed-out') {
        if (v.authBackend === 'agy') return null;
        return {
          label: 'Sign in to agent',
          run: () => focusSettingsAgentSignin(v.authBackend || undefined),
        };
      }
      if (v.state !== 'died-tasks' || !(v.diedTasks || []).length) return null;
      return {
        label: v.diedCount === 1 ? 'Ask the session to re-run it' : 'Ask the session to re-run them',
        run: () => sendDiedTaskRerun(sessionId, v.diedTasks, v.diedCause),
      };
    },
  },
  // ── Session facts (wire `config` section: model, effort,
  // permissionMode + permissionKind + permissionEchoed). Wire-first: the
  // backend's own echoes where the protocol has them, the launch config
  // otherwise — and the explainer says which. Quiet chips: they live in
  // the expanded header and the pane, never the collapsed one-liner.
  model: {
    label: 'Model',
    priority: 28,
    unavailable: 'Not reported yet — appears once the agent names its model (or its launch settings do).',
    icon: 'hexagon',
    chip: (v) => (v.shortName
      ? `⬡ ${v.shortName}${v.effort ? ` · ${v.effort}` : ''}`
      : `⬡ ${v.effort} effort`),
    explain: (v) => {
      const lines = [v.model
        ? `This session runs on ${v.model}.`
        : "The agent hasn't named its model yet — it runs on its own default."];
      if (v.effort) {
        lines.push(`Reasoning effort is set to “${v.effort}” — how hard the model may think before answering. A setting, not a measurement.`);
      }
      const caveat = vitalsRecoveredCaveat(v.recoveredAtEpoch);
      if (caveat) lines.push(caveat);
      return lines;
    },
    // Model and reasoning effort (with permissions and tools) are
    // per-session settings, editable through the launch-config sheet for
    // external-agent sessions — surface that entry point right where a
    // reader inspecting the model facts goes looking for it. Native
    // sessions have no sheet, so they get no dead button.
    action: (v, sessionId) => {
      const actions = [];
      const sid = String(sessionId || '').trim();
      const backend = sid && sessionConfigSource(sessionConfigMetadata(sid));
      if (backend && backend !== 'agy' && typeof window.openSessionConfigModal === 'function') {
        actions.push({
          label: 'Change for this session — Launch config...',
          run: () => window.openSessionConfigModal(sid),
        });
      }
      if (v.model) actions.push({ label: 'Copy model id', run: () => vitalsCopyText(v.model) });
      return actions.length ? actions : null;
    },
  },
  permissions: {
    label: 'Permissions',
    priority: 55,
    unavailable: 'Not reported yet — appears once the agent (or its launch settings) states a permission mode.',
    icon: 'shield',
    chip: (v) => `🛡 ${v.label}`,
    explain: (v) => {
      const lines = [...v.lines];
      lines.push(`In the agent's own vocabulary: “${v.mode}”.`);
      const caveat = vitalsRecoveredCaveat(v.recoveredAtEpoch);
      if (caveat) {
        // Recovered modes are also unconfirmed (echoed stays false) —
        // the dated caveat carries both facts in one line.
        lines.push(caveat);
      } else if (!v.echoed) {
        lines.push("This is the launch setting — the agent hasn't confirmed it yet.");
      }
      return lines;
    },
  },
  worktree: {
    label: 'Worktree',
    priority: 20,
    unavailable: 'Working directly in the project folder (its main checkout) — not in an isolated worktree copy.',
    icon: 'folder',
    chip: () => '⧉',
    factText: () => 'worktree',
    explain: (v) => {
      const lines = [
        'This agent works in its own copy of the project (a git worktree), so agents working in parallel never disturb each other.',
        `Branch: ${v.branch}`,
      ];
      if (v.path) lines.push(`Folder: ${v.path}`);
      if (v.baseBranch) lines.push(`Started from ${v.baseBranch}${v.baseSha ? ` @ ${v.baseSha.slice(0, 12)}` : ''}`);
      return lines;
    },
    action: (v) => (v.path ? { label: 'Copy folder path', run: () => vitalsCopyText(v.path) } : null),
  },
  // The daemon-probed stranded-work chip (grid envelope
  // `worktree_state`): unlike the vitals-fed `dirty`/`unpushed` chips it
  // outlives the session, so an interrupted or dead card still states
  // that its checkout holds work that exists nowhere else. Shown only
  // when something IS stranded (or the checkout is gone) — clean stays
  // quiet, unknown claims nothing.
  'worktree-state': {
    label: 'Worktree state',
    priority: 58,
    icon: 'pencil',
    chip: (v) => v.text,
    factText: (v) => v.text,
    explain: (v) => v.lines,
  },
  branch: {
    label: 'Branch',
    priority: 30,
    icon: 'branch',
    chip: (v) => `⎇ ${v.branch}`,
    explain: (v) => [`“${v.branch}” is the git branch this agent is working on.`],
    action: (v) => ({ label: 'Copy branch name', run: () => vitalsCopyText(v.branch) }),
  },
  dirty: {
    label: 'Uncommitted changes',
    priority: 60,
    quiet: 'Nothing uncommitted — the working folder is clean.',
    icon: 'pencil',
    chip: (v) => `●${v.count}`,
    factText: (v) => `${v.count} dirty`,
    explain: (v) => {
      const lines = [
        `${v.count} file${v.count === 1 ? ' has' : 's have'} changes that aren't committed to git yet.`,
        'Normal while the agent works — they become permanent history once committed.',
      ];
      // Honesty line, same pattern as the divergence card: WHERE the
      // count was measured. The probe follows the checkout the agent
      // actually works in, and "View the changes" lists that same
      // checkout's uncommitted files.
      if (v.checkout) lines.push(`Counted at ${v.checkout}.`);
      return lines;
    },
    action: (v, sessionId) => ({ label: 'View the changes', run: () => vitalsOpenChangesTab(sessionId) }),
  },
  divergence: {
    label: 'Ahead / behind',
    priority: 40,
    quiet: 'No primary branch to compare with.',
    icon: 'updown',
    chip: (v) => `+${v.ahead}/−${v.behind}`,
    explain: (v) => {
      const lines = [
        `Compared with ${v.primaryRef}: this branch has ${v.ahead} commit${v.ahead === 1 ? '' : 's'} of its own and is missing ${v.behind} from there.`,
      ];
      // Honesty line: WHERE the numbers were measured. The probe follows
      // the checkout the agent actually works in (which can be a worktree,
      // not the registered project root), and the popover says so.
      if (v.checkout) lines.push(`vs ${v.primaryRef} · at ${v.checkout}`);
      return lines;
    },
  },
  parity: {
    label: 'Merge readiness',
    priority: 90,
    quiet: 'No merge check needed — this branch is not diverged from the primary.',
    icon: (v) => (v.conflict ? 'triangle' : 'check'),
    chip: (v) => (v.conflict ? '⚠' : '✓'),
    factText: (v) => (v.conflict ? 'conflict' : 'clean'),
    explain: (v) => (v.conflict
      ? [`Merging this work into ${v.primaryRef} would CONFLICT — overlapping edits need a decision before it can land.`]
      : [`Merging this work into ${v.primaryRef} would apply cleanly right now.`]),
    brief: (v) => (v.conflict ? `Merge conflict with ${v.primaryRef}` : ''),
    action: (v, sessionId) => (v.conflict
      ? { label: 'Open the merge card', run: () => openSessionWorktreeMergeCard(sessionId) }
      : null),
  },
  unpushed: {
    label: 'Unpushed commits',
    priority: 35,
    quiet: 'Nothing waiting to be pushed (or no upstream is configured).',
    icon: 'push',
    chip: (v) => `⇡${v.count}`,
    factText: (v) => `${v.count} unpushed`,
    explain: (v) => [
      `${v.count} commit${v.count === 1 ? '' : 's'} on this branch exist${v.count === 1 ? 's' : ''} only on this machine — not pushed to the shared repository yet.`,
    ],
  },
  'primary-unpushed': {
    label: 'Unpushed on primary',
    priority: 25,
    quiet: 'Nothing unpushed on the primary branch.',
    icon: 'push',
    chip: (v) => `${v.primaryName}⇡${v.count}`,
    // The generic glyph strip only takes LEADING glyphs, so this chip's
    // mid-string ⇡ needs an explicit glyph-free fact-line twin.
    factText: (v) => `${v.count} unpushed on ${v.primaryName}`,
    explain: (v) => [
      `The primary branch ${v.primaryName} has ${v.count} commit${v.count === 1 ? '' : 's'} that ${v.count === 1 ? 'hasn’t' : 'haven’t'} been pushed yet.`,
    ],
  },
  'cache-hit': {
    label: 'Prompt cache',
    priority: 15,
    quiet: 'No cache reading on the last request.',
    icon: 'bolt',
    chip: (v) => `⚡${v.hitPct}%`,
    explain: (v) => {
      const lines = [
        `${v.hitPct}% of the last request was answered from the provider's prompt cache.`,
        'Cached input is far cheaper and faster than fresh input.',
      ];
      const caveat = vitalsRecoveredCaveat(v.recoveredAtEpoch);
      if (caveat) lines.push(caveat);
      return lines;
    },
  },
  'cache-ttl': {
    label: 'Cache freshness',
    priority: 45,
    quiet: "This provider doesn't report how long its cache stays warm.",
    icon: 'clock',
    chip: (v) => (v.cold ? '✗' : `⏳${v.countdown}`),
    factText: (v) => (v.cold ? 'cache cold' : v.countdown),
    explain: (v) => {
      const lines = v.cold
        ? [
          'The prompt cache went cold — the next request rebuilds it.',
          'Nothing is broken; the next turn just costs a little more once.',
        ]
        : [
          `The prompt cache stays warm for another ${v.countdown}.`,
          'If the session idles past that, the next request rebuilds it — slower and pricier.',
        ];
      const caveat = vitalsRecoveredCaveat(v.recoveredAtEpoch);
      if (caveat) lines.push(caveat);
      return lines;
    },
  },
  limit: {
    label: 'Rate limit',
    priority: 80,
    // Percentages render only when the provider actually reported one
    // (Claude Code 2.1.2xx dropped `utilization` from rate_limit_event in
    // normal operation — live wire re-verified on 2.1.215: {"status",
    // "resetsAt","rateLimitType","overageStatus",…}, no utilization — and
    // its statusline feed, which does carry used_percentage, never fires
    // in the print mode we drive it in). Without one the chip stays
    // honest: named window, status mark, and the reset countdown we DO
    // know — never a synthesized number. The countdown is EXACT from the
    // provider's reset epoch and ticks client-side; a window whose reset
    // epoch passed reads "reset" (its last report describes the previous
    // window) until the next report. Chips always speak the SHORT window
    // grammar ("▮95% 7d-overage · ↻6:12:03") — a full provider sentence
    // in a header chip is the failure mode; the pane keeps the full name.
    // The overage ("extra usage") window gets its own glyph: beside the
    // base 7d chip a pixel-identical gauge is what made two real windows
    // read as a duplicate.
    icon: (v) => (String(v.label || '').includes('overage') ? 'gauge-plus' : 'gauge'),
    // A window from a SUPERSEDED credential era (`accountPrior`: the
    // daemon signed into another account, but this agent's backend has
    // not restarted since, so these numbers are still that sign-in's
    // truth) says "still ‹account›" — the explicit cue that keeps two
    // eras' chips on one grid from reading as duplicate or conflicting
    // data.
    chip: (v) => {
      const label = vitalsLimitLabelShort(v.label);
      const acct = vitalsLimitAccountShort(v.account);
      const suffix = acct ? (v.accountPrior ? ` · still ${acct}` : ` · ${acct}`) : '';
      if (v.rolled) return `${label} reset${suffix}`;
      const reset = v.reset ? ` · ↻${v.reset}` : '';
      if (v.usedPct !== null) return `▮${v.usedPct}% ${label}${reset}${suffix}`;
      const mark = v.severity === 'crit' ? '⛔' : v.severity === 'warn' ? '⚠' : v.statusWord;
      return `${label} ${mark}${reset}${suffix}`;
    },
    // Fact-line twin of the chip grammar: the gauge icon plus severity
    // color carry what the ⛔/⚠/▮ glyphs said, so the mark is always the
    // provider's word.
    factText: (v) => {
      const label = vitalsLimitLabelShort(v.label);
      const acct = vitalsLimitAccountShort(v.account);
      const suffix = acct ? (v.accountPrior ? ` · still ${acct}` : ` · ${acct}`) : '';
      if (v.rolled) return `${label} reset${suffix}`;
      const reset = v.reset ? ` · ↻${v.reset}` : '';
      if (v.usedPct !== null) return `${v.usedPct}% ${label}${reset}${suffix}`;
      return `${label} ${v.statusWord}${reset}${suffix}`;
    },
    explain: (v) => {
      const lines = [];
      const wall = formatLimitResetWallClock(v.resetsAtEpoch);
      if (v.rolled) {
        lines.push(`The provider's ${vitalsLimitLabelLong(v.label)} window has reset${wall ? ` (at ${wall})` : ''} — the last report predates it, so current usage is unknown until the agent's next model call refreshes it.`);
        if (v.account && v.accountPrior) lines.push(vitalsLimitPriorAccountLine(v.account));
        return lines;
      }
      if (v.usedPct !== null) {
        lines.push(`${v.usedPct}% of the provider's ${vitalsLimitLabelLong(v.label)} usage allowance is used.`);
      } else {
        lines.push(`The provider reports its ${vitalsLimitLabelLong(v.label)} allowance as “${v.statusWord}” — it doesn't share an exact percentage.`);
      }
      if (v.reset) lines.push(`The window resets in ${v.reset}${wall ? ` — at ${wall}` : ''}.`);
      if (v.severity === 'crit') lines.push('When an allowance runs out, the provider pauses this agent until the window resets.');
      else if (v.severity === 'warn') lines.push('If the window fills up, the provider will pause this agent until it resets.');
      if (v.account && v.accountPrior) lines.push(vitalsLimitPriorAccountLine(v.account));
      else if (v.account) lines.push(`This window belongs to the “${v.account}” sign-in — sessions running under a different account track their own windows.`);
      if (v.observedAgo) lines.push(`Last provider report: ${v.observedAgo} ago. Windows are account-wide, so any session's report updates this.`);
      return lines;
    },
    brief: (v) => {
      const still = v.account && v.accountPrior
        ? ` — still under the “${vitalsLimitAccountShort(v.account)}” sign-in`
        : '';
      if (v.rolled) return `${vitalsLimitLabelLong(v.label)} limit: window reset — awaiting a fresh report${still}`;
      // Name the driver: a hard status outranks the percentage.
      const what = v.usedPct !== null && v.usedPct >= 90 ? `${v.usedPct}% used`
        : v.statusWord !== 'ok' ? v.statusWord
          : `${v.usedPct}% used`;
      return `${vitalsLimitLabelLong(v.label)} limit: ${what}${v.reset ? ` — resets in ${v.reset}` : ''}${still}`;
    },
  },
  // ── Grid envelope (catalog-row `agenda` + `boot` blocks, served
  // precomputed by grid_envelope.rs — one daemon payload, no SPA
  // joins). Quiet session-facts chips like model/permissions; only a
  // ghost elevates.
  'agenda-source': {
    label: 'Source item',
    priority: 27,
    icon: 'bolt',
    chip: (v) => `⚡ ${v.shortId}`,
    // Hover = explain[0], so the full title rides the chip tooltip.
    explain: (v) => [
      v.title
        ? `Fired from agenda item “${v.title}”.`
        : 'Fired from an agenda item (title unavailable — the item may be gone).',
      `Item id: ${v.itemId}`,
    ],
    action: (v) => {
      const actions = [];
      if (typeof agendaOpenInspector === 'function') {
        actions.push({
          label: 'Open the agenda card',
          run: () => {
            if (typeof switchTab === 'function') switchTab('agenda');
            agendaOpenInspector(v.itemId);
          },
        });
      }
      actions.push({ label: 'Copy item id', run: () => vitalsCopyText(v.itemId) });
      return actions;
    },
  },
  'agenda-occurrence': {
    label: 'Occurrence',
    priority: 26,
    icon: (v) => (v.state === 'started' ? 'dots' : v.state === 'completed' ? 'check' : 'triangle'),
    chip: (v) => `${v.glyph} ${v.state}${v.attempt > 0 ? ` · attempt ${v.attempt}` : ''}`,
    // The occurrence object is the extensible slot: Track AO's
    // attestation lands beside `state` on the same wire, and the served
    // safe-to-stop derivation (grid_envelope.rs — the durable journal
    // facts, which process state can never talk away) drives the
    // machine-scoped stop copy here and in the stop confirms.
    explain: (v) => {
      const lines = [];
      if (v.stop === 'kills_live_run') {
        lines.push(`This session is the live run of ${v.itemTitle ? `agenda item “${v.itemTitle}”` : 'an agenda item'} — stopping it kills that run (the occurrence records failed).`);
      } else if (v.stop === 'owed_work') {
        lines.push('An agenda occurrence behind this session is still owed work — started, no terminal — regardless of what the process looks like. A resume successor carries it; stopping this superseded session does not settle the debt.');
      } else if (v.state === 'started') {
        lines.push('This firing is still running — no terminal record yet.');
      } else {
        lines.push(`This firing resolved: ${v.state}. No agenda-owed work behind this session.`);
      }
      if (v.lineageRole === 'superseded') {
        lines.push('This session is a superseded lineage member — the resume tip carries the occurrence now.');
      }
      if (v.attempt > 0) {
        lines.push(`Attempt ${v.attempt} — a bounded auto-retry of the same spent cause.`);
      }
      lines.push(`Occurrence id: ${v.occurrenceId}`);
      return lines;
    },
    brief: (v) => (v.stop === 'kills_live_run'
      ? 'Live agenda run — stopping kills it'
      : v.stop === 'owed_work' ? 'Agenda work still owed behind this session' : ''),
    action: (v) => [
      { label: 'Copy occurrence id', run: () => vitalsCopyText(v.occurrenceId) },
    ],
  },
  'agenda-attestation': {
    label: 'Self-report',
    priority: 25.5,
    icon: 'pencil',
    // The Q8 labeling law: the self-report axis wears its own ◆/◇ mark
    // and says self-reported — never the transport glyphs above.
    chip: (v) => (v.outcome ? `◆ self-reported: ${v.outcome}` : '◇ no self-report'),
    explain: (v) => (v.outcome
      ? [
        `The session's own report on its goal: ${v.outcome} — not verified.`,
        ...(v.note ? [`“${v.note}”`] : []),
        'Full attestation history is on the agenda card (under the hood).',
      ]
      : [
        'No self-report exists for this run — the session ended without attesting. Absence, not failure.',
      ]),
  },
  'sealed-inputs': {
    label: 'Sealed inputs',
    priority: 25,
    icon: 'shield',
    chip: (v) => `⛉ ${v.count} sealed`,
    explain: (v) => [
      `${v.count} sealed input${v.count === 1 ? '' : 's'} rode this firing — digest-bound copies of what the approval covered.`,
      ...v.refs.map((ref) => `${ref.name} — sha256 ${ref.shortDigest}`),
    ],
    action: (v) => v.refs.map((ref) => ({
      label: `Copy full sha256 — ${ref.name} (${ref.shortDigest})`,
      run: () => vitalsCopyText(ref.sha256),
    })),
  },
  boot: {
    label: 'Boot era',
    priority: 24,
    icon: (v) => (v.ghost ? 'slash' : 'clock'),
    chip: (v) => (v.ghost ? '👻 ghost' : v.era === 'preboot' ? '↻ pre-boot' : '↻ this boot'),
    explain: (v) => {
      if (v.ghost) {
        return [
          'This session predates the current daemon boot and no live wrapper backs it — a ghost window.',
          'Closing it is safe; nothing is running behind it.',
        ];
      }
      return [
        v.era === 'preboot'
          ? 'This session predates the current daemon boot.'
          : 'This session belongs to the current daemon boot.',
        v.liveWrapper
          ? 'A live wrapper backs it right now.'
          : 'No live wrapper backs it right now.',
      ];
    },
    brief: (v) => (v.ghost ? 'Ghost — pre-boot, nothing behind it; safe to close' : ''),
  },
  // Update-abstraction §3 (R4): a session still FINISHING on a draining
  // sibling daemon. Chip copy is grade-1 (the product event — never a
  // port, boot id, or drain word); the explainer pane is the mechanics
  // reveal. The old-build indicator is the copy split itself: a
  // different build (the daemon's R-A1 stamp compare) reads "previous
  // version", the same build reads "previous daemon".
  'held-by': {
    label: 'Previous daemon',
    priority: 26,
    icon: 'clock',
    chip: (v) => (v.sameBuild
      ? '⏳ finishing on the previous daemon'
      : '⏳ finishing on the previous version'),
    explain: (v) => {
      const lines = [
        v.sameBuild
          ? 'This session is still running on the previous daemon process — the same build as the one serving this dashboard.'
          : 'This session is still running on the previous daemon, which runs a different (older) build than the one serving this dashboard.',
        'It keeps working there until it finishes, then continues here — sessions are never moved mid-flight.',
        'Messages you send route to it where it runs; other actions wait until it moves here.',
      ];
      lines.push(`Held by :${v.port}${v.bootId ? ` — boot ${v.bootId}` : ''}${v.phase ? ` — ${v.phase}` : ''}`);
      if (v.gitSha || v.builtAt) {
        lines.push(`Its build: ${[v.gitSha ? `commit ${v.gitSha}` : '', v.builtAt ? `built ${v.builtAt}` : ''].filter(Boolean).join(' · ')}`);
      }
      if (v.parkedUntil) {
        lines.push(`Rate-limit parked until ${formatLimitResetWallClock(v.parkedUntil)}.`);
      }
      return lines;
    },
    brief: (v) => (v.sameBuild ? 'Finishing on the previous daemon' : 'Finishing on the previous version'),
  },
};

// Fixed display order for chips and the glossary (semantic, not priority:
// priority only governs which chips stay visible when space is scarce).
// model + permissions form the session-facts group, right after the live
// activity signal.
const VITALS_SYMBOL_ORDER = [
  'health', 'activity', 'model', 'permissions', 'agenda-source',
  'agenda-occurrence', 'agenda-attestation', 'sealed-inputs', 'held-by', 'boot', 'worktree', 'worktree-state', 'branch', 'dirty',
  'divergence', 'parity', 'unpushed', 'primary-unpushed', 'cache-hit',
  'cache-ttl', 'limit',
];

// Seconds until the prompt cache goes cold, from the server-stamped
// activity anchor; null when the provider's TTL is unknown (receipt-only).
function sessionCacheCountdownSeconds(cache) {
  const ttl = Number(cache?.ttlSeconds);
  const anchor = Number(cache?.lastActivityEpoch);
  if (!ttl || !anchor) return null;
  return Math.round(ttl - (Date.now() / 1000 - anchor));
}

function formatCacheCountdown(seconds) {
  const s = Math.max(0, Number(seconds) || 0);
  return `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, '0')}`;
}

// Coarse "~2h" grammar for moment-in-time prose (toast lines). Chips and
// pane sentences use formatLimitResetExact instead — they tick.
function formatLimitReset(resetsAtEpoch) {
  const remaining = Number(resetsAtEpoch) - Date.now() / 1000;
  if (!Number.isFinite(remaining) || remaining <= 0) return '';
  if (remaining >= 86400) return `${Math.round(remaining / 86400)}d`;
  if (remaining >= 3600) return `${Math.round(remaining / 3600)}h`;
  return `${Math.max(1, Math.round(remaining / 60))}m`;
}

// Exact countdown from the provider's own reset epoch, precision scaled
// to magnitude: "2d 6h" a day+ out, "3:38:12" under a day, "38:12" under
// an hour — never a rounded "~2h". Empty once the epoch passes (the
// window rolled). Ticks client-side from the server-stamped epoch, the
// cache-ttl pattern: no per-second wire traffic.
function formatLimitResetExact(resetsAtEpoch) {
  const remaining = Math.floor(Number(resetsAtEpoch) - Date.now() / 1000);
  if (!Number.isFinite(remaining) || remaining <= 0) return '';
  if (remaining >= 86400) {
    return `${Math.floor(remaining / 86400)}d ${Math.floor((remaining % 86400) / 3600)}h`;
  }
  const hours = Math.floor(remaining / 3600);
  const minutes = Math.floor((remaining % 3600) / 60);
  const seconds = remaining % 60;
  const mmss = `${minutes}:${String(seconds).padStart(2, '0')}`;
  return hours > 0 ? `${hours}:${String(minutes).padStart(2, '0')}:${String(seconds).padStart(2, '0')}` : mmss;
}

// Absolute wall-clock form of a reset epoch for pane sentences ("3:30 PM",
// "Jul 22, 6:00 AM" when not today), in the viewer's locale. Empty when
// the epoch is absent.
function formatLimitResetWallClock(resetsAtEpoch) {
  const epoch = Number(resetsAtEpoch);
  if (!Number.isFinite(epoch) || epoch <= 0) return '';
  const at = new Date(epoch * 1000);
  const time = at.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
  return at.toDateString() === new Date().toDateString()
    ? time
    : `${at.toLocaleDateString([], { month: 'short', day: 'numeric' })}, ${time}`;
}

// A window whose provider-stated reset epoch has passed: its last report
// (status AND percentage) describes the PREVIOUS window, so nothing in it
// may keep claiming the current one — severity drops and the chip says
// "reset" until the next report replaces it.
function limitWindowRolled(w) {
  const resetsAt = Number(w?.resetsAtEpoch);
  return Number.isFinite(resetsAt) && resetsAt > 0 && resetsAt <= Date.now() / 1000;
}

function limitStatusSeverity(status) {
  const s = String(status || '').trim().toLowerCase();
  if (!s || s === 'allowed') return '';
  if (s === 'allowed_warning') return 'warn';
  return 'crit'; // rejected / limited / queueing / anything non-allowed
}

// Status severity with the rolled degradation applied — the one severity
// derivation for the chip model AND the escalation alerts, so the toast
// and the chip can never disagree about a window again.
function effectiveLimitSeverity(w) {
  if (limitWindowRolled(w)) return '';
  return limitStatusSeverity(w?.status);
}

function limitStatusWord(status, severity) {
  if (severity === 'crit') return 'limited';
  if (severity === 'warn') return 'getting high';
  return 'ok';
}

// Chip models for one session: [{ id, key, label, text, severity,
// elevated, priority, explainLines, action, ticking }]. `vitals` may be
// null (a worktree session with no vitals yet still gets health +
// worktree). The health model is synthesized last and leads the list.
function vitalsChipModels(vitals, meta, sessionId) {
  const models = [];
  const push = (key, id, value, extra = {}) => {
    const def = VITALS_SYMBOLS[key];
    if (!def) return;
    // severity = attention (elevates the chip, feeds the health dot);
    // tone = cosmetic tint only. A fresh session's 0% cache hit is
    // expensive (red TEXT) but not wrong (never a red health dot).
    const severity = extra.severity || '';
    const tone = extra.tone !== undefined ? extra.tone : severity;
    const chipText = def.chip(value);
    models.push({
      id: id || key,
      key,
      label: def.label,
      priority: def.priority,
      text: chipText,
      // Header fact-line rendering (grid redesign): a monoline stroke
      // icon plus the glyph-free text. `text` stays the legacy glyph
      // grammar for the Focus rail / Station segment consumers.
      icon: typeof def.icon === 'function' ? def.icon(value) : (def.icon || ''),
      factText: def.factText ? def.factText(value) : vitalsChipFactTextFromChip(chipText),
      severity,
      tone,
      elevated: severity === 'warn' || severity === 'crit',
      explainLines: def.explain({ ...value, severity }),
      // Short attention phrase for the health culprit list; symbols
      // without one fall back to "label: chip text" there.
      brief: def.brief ? (def.brief({ ...value, severity }) || '') : '',
      action: def.action ? (def.action(value, sessionId) || null) : null,
      ticking: !!extra.ticking,
      // Render-identity override for ticking chips: excludes the parts
      // that move every second so the 1 Hz ticker hits the stable-DOM
      // fast path instead of rebuilding the row.
      sig: extra.sig,
    });
  };

  // Session facts (the `config` section). The configured effort also
  // decorates the live thinking chip — one wire carrier, two readouts.
  const facts = vitals?.config && typeof vitals.config === 'object' ? vitals.config : null;
  const factsEffort = String(facts?.effort || '').trim();

  const act = deriveSessionActivity(vitals?.activity);
  if (act) {
    push('activity', 'activity', {
      state: act.state,
      effort: factsEffort,
      hasHeartbeat: act.hasHeartbeat,
      elapsedText: formatActivityElapsed(act.elapsed),
      quietText: formatActivityElapsed(act.quiet),
      reset: act.resetsAtEpoch ? formatLimitResetExact(act.resetsAtEpoch) : '',
      bgTasks: act.backgroundTasks,
      bgCount: act.backgroundTasks.length,
      diedTasks: act.diedTasks || [],
      diedCount: (act.diedTasks || []).length,
      diedCause: act.diedCause || '',
      authFailure: act.authFailure || '',
      authBackend: act.authBackend || '',
    }, {
      // Calm while genuinely working (parked included — waiting on its
      // own background work is normal); attention (health dot) for
      // stalled, rate-limited, died-tasks, and signed-out — the states
      // that mean "waiting on something other than the model's own
      // work" (and for died-tasks/signed-out, a wait that will not end
      // by itself).
      severity: act.state === 'stalled' || act.state === 'rate-limited' || act.state === 'died-tasks' || act.state === 'signed-out' ? 'warn' : '',
      ticking: true,
      sig: `${act.state}|${factsEffort}|${act.hasHeartbeat ? 1 : 0}|${act.backgroundTasks.join(';')}|${(act.diedTasks || []).join(';')}|${act.diedCause || ''}|${act.authFailure || ''}`,
    });
  }

  if (facts) {
    const model = String(facts.model || '').trim();
    if (model || factsEffort) {
      push('model', 'model', {
        model,
        shortName: vitalsModelShortName(model),
        effort: factsEffort,
        recoveredAtEpoch: Number(facts.modelRecoveredAtEpoch) || 0,
      });
    }
    const mode = String(facts.permissionMode || '').trim();
    if (mode) {
      const display = permissionDisplay(String(facts.permissionKind || '').trim(), mode);
      push('permissions', 'permissions', {
        label: display.label,
        lines: display.lines,
        mode,
        echoed: facts.permissionEchoed === true,
        recoveredAtEpoch: Number(facts.permissionRecoveredAtEpoch) || 0,
      }, {
        // Cosmetic tint only: a chosen bypass/ungated configuration is
        // worth noticing, but it is not a failure — no health-dot
        // severity, no elevation into the collapsed header.
        severity: '',
        tone: display.tone || '',
      });
    }
  }

  const worktree = meta?.worktree && typeof meta.worktree === 'object' ? meta.worktree : null;
  if (worktree?.branch) {
    push('worktree', 'worktree', {
      branch: worktree.branch,
      path: worktree.path || '',
      baseBranch: worktree.baseBranch || '',
      baseSha: worktree.baseSha || '',
    });
  }

  // Grid envelope (the catalog-row `agenda` + `boot` blocks).
  const agendaMeta = meta?.agenda && typeof meta.agenda === 'object' ? meta.agenda : null;
  if (agendaMeta?.itemId) {
    push('agenda-source', 'agenda-source', {
      itemId: agendaMeta.itemId,
      shortId: agendaMeta.itemId.length > 12 ? agendaMeta.itemId.slice(0, 12) : agendaMeta.itemId,
      title: agendaMeta.itemTitle || '',
    });
    const occurrence = agendaMeta.occurrence;
    if (occurrence?.id) {
      const state = occurrence.state || 'started';
      push('agenda-occurrence', 'agenda-occurrence', {
        occurrenceId: occurrence.id,
        state,
        glyph: ({ started: '▶', completed: '✓', failed: '✕', missed: '⌀', unknown: '?' })[state] || '▸',
        lineageRole: occurrence.lineageRole || '',
        stop: occurrence.stop || '',
        attempt: occurrence.attempt || 0,
        itemTitle: agendaMeta.itemTitle || '',
      }, {
        // A live firing's stop hazard and the owed-work debt elevate
        // with the transport failure classes — the ruled prominence.
        tone: state === 'failed' || state === 'unknown' || state === 'missed'
          || occurrence.stop === 'kills_live_run' || occurrence.stop === 'owed_work' ? 'warn' : '',
      });
      // The self-report axis (Track AO): its own chip, never blended
      // into the transport state word — and the derived absence state
      // on terminal runs (◇, neutral, never anomaly).
      if (occurrence.attestation) {
        push('agenda-attestation', 'agenda-attestation', {
          outcome: occurrence.attestation.outcome,
          note: occurrence.attestation.note || '',
        });
      } else if (state !== 'started') {
        push('agenda-attestation', 'agenda-attestation', { outcome: '', note: '' });
      }
    }
    const sealedRefs = Array.isArray(agendaMeta.sealedInputs) ? agendaMeta.sealedInputs : [];
    if (sealedRefs.length) {
      push('sealed-inputs', 'sealed-inputs', {
        count: sealedRefs.length,
        refs: sealedRefs.map((ref) => ({
          name: String(ref.locator || '').split('/').pop() || 'input',
          sha256: ref.sha256,
          // The one short-digest formatter (ui2-agenda.js) — shared,
          // never re-minted here.
          shortDigest: agendaShortDigest(ref.sha256),
        })),
      });
    }
  }
  const bootMeta = meta?.boot && typeof meta.boot === 'object' ? meta.boot : null;
  if (bootMeta?.era) {
    push('boot', 'boot', {
      era: bootMeta.era,
      liveWrapper: bootMeta.liveWrapper === true,
      ghost: bootMeta.ghost === true,
    }, {
      severity: bootMeta.ghost ? 'warn' : '',
    });
  }
  if (bootMeta?.heldBy) {
    push('held-by', 'held-by', {
      port: bootMeta.heldBy.port,
      bootId: bootMeta.heldBy.bootId || '',
      phase: bootMeta.heldBy.phase || '',
      sameBuild: bootMeta.heldBy.sameBuild === true,
      gitSha: bootMeta.heldBy.version?.gitSha || '',
      builtAt: bootMeta.heldBy.version?.builtAt || '',
      parkedUntil: bootMeta.heldBy.limitPark?.resetsAtEpoch || 0,
    });
  }
  const worktreeState = meta?.worktreeState && typeof meta.worktreeState === 'object'
    ? meta.worktreeState
    : null;
  if (worktreeState) {
    const stranded = [];
    if (worktreeState.dirty) stranded.push('dirty');
    if (worktreeState.unpushed) stranded.push('unpushed');
    const gone = worktreeState.state === 'missing';
    if (stranded.length || gone) {
      const lines = [];
      if (gone) {
        lines.push('The checkout this session worked in is gone (removed or reclaimed).');
      }
      if (worktreeState.dirty) {
        lines.push('Uncommitted changes are sitting in the worktree — work that exists nowhere else until committed.');
      }
      if (worktreeState.unpushed) {
        lines.push(`Commits on ${worktreeState.branch ? `“${worktreeState.branch}”` : 'the worktree branch'} exist only on this machine — not pushed anywhere${Number(worktreeState.ahead) > 0 ? ` (${worktreeState.ahead} ahead of upstream)` : ''}.`);
      }
      lines.push('Probed by the daemon from the checkout itself, so it stays honest after the session ends.');
      push('worktree-state', 'worktree-state', {
        text: gone
          ? '⧉ worktree gone'
          : (stranded.length === 1 && worktreeState.dirty ? '⧉ dirty worktree'
            : (stranded.length === 1 ? '⧉ unpushed worktree' : '⧉ dirty+unpushed')),
        lines,
      }, {
        // Stranded work IS attention: elevate like the ghost chip. A
        // gone checkout is a neutral fact — nothing left to strand.
        severity: stranded.length ? 'warn' : '',
      });
    }
  }

  const git = vitals?.git && typeof vitals.git === 'object' ? vitals.git : null;
  if (git) {
    const branch = String(git.branch || '').trim();
    if (branch) push('branch', 'branch', { branch });
    const dirty = Number(git.dirtyFiles) || 0;
    if (dirty > 0) {
      push('dirty', 'dirty', { count: dirty, checkout: String(git.checkout || '').trim() });
    }
    const primaryRef = String(git.primaryRef || '').trim();
    if (primaryRef) {
      push('divergence', 'divergence', {
        ahead: Number(git.ahead) || 0,
        behind: Number(git.behind) || 0,
        primaryRef,
        checkout: String(git.checkout || '').trim(),
      });
    }
    const parity = String(git.mergeParity || '').trim();
    if (parity === 'clean' || parity === 'conflict') {
      const conflict = parity === 'conflict';
      push('parity', 'parity', { conflict, primaryRef: primaryRef || 'the primary branch' },
        { severity: conflict ? 'crit' : 'ok' });
    }
    if (git.unpushed !== null && git.unpushed !== undefined) {
      push('unpushed', 'unpushed', { count: Number(git.unpushed) || 0 });
    }
    if (git.primaryUnpushed !== null && git.primaryUnpushed !== undefined && primaryRef) {
      push('primary-unpushed', 'primary-unpushed', {
        primaryName: primaryRef.replace(/^origin\//, ''),
        count: Number(git.primaryUnpushed) || 0,
      });
    }
  }

  const cache = vitals?.cache && typeof vitals.cache === 'object' ? vitals.cache : null;
  if (cache) {
    const cacheRecoveredAt = Number(cache.recoveredAtEpoch) || 0;
    const hitRaw = Number(cache.hitPct);
    if (Number.isFinite(hitRaw) && cache.hitPct !== null && cache.hitPct !== undefined) {
      const hitPct = Math.max(0, Math.min(100, hitRaw));
      push('cache-hit', 'cache-hit', { hitPct, recoveredAtEpoch: cacheRecoveredAt }, {
        severity: hitPct >= 90 ? 'ok' : '',
        tone: hitPct >= 90 ? 'ok' : hitPct >= 50 ? 'warn' : 'crit',
      });
    }
    const remaining = sessionCacheCountdownSeconds(cache);
    if (remaining !== null) {
      if (remaining > 0) {
        push('cache-ttl', 'cache-ttl', {
          cold: false,
          countdown: formatCacheCountdown(remaining),
          recoveredAtEpoch: cacheRecoveredAt,
        }, { severity: '', tone: remaining <= 60 ? 'crit' : '', ticking: true });
      } else {
        push('cache-ttl', 'cache-ttl', { cold: true, countdown: '', recoveredAtEpoch: cacheRecoveredAt });
      }
    }
  }

  const limits = Array.isArray(vitals?.limits) ? vitals.limits : [];
  for (const w of limits) {
    const label = String(w?.label || '').trim() || 'window';
    const rolled = limitWindowRolled(w);
    const pctRaw = Number(w?.usedPct);
    const usedPct = !rolled && Number.isFinite(pctRaw) && w?.usedPct !== null && w?.usedPct !== undefined
      ? Math.max(0, Math.min(100, pctRaw))
      : null;
    const statusSeverity = effectiveLimitSeverity(w);
    let severity = statusSeverity;
    if (usedPct !== null) {
      if (usedPct >= 90) severity = 'crit';
      else if (usedPct >= 70 && severity !== 'crit') severity = 'warn';
    }
    const reset = rolled ? '' : (w?.resetsAtEpoch ? formatLimitResetExact(w.resetsAtEpoch) : '');
    // "Last reported" honesty, only once it matters: providers announce
    // windows on model calls, so a couple of minutes of quiet is normal.
    const observedAt = Number(w?.observedAtEpoch);
    const observedAgoSecs = Number.isFinite(observedAt) && observedAt > 0
      ? Math.floor(Date.now() / 1000 - observedAt)
      : null;
    // Credential-era attribution: present while the daemon sees more
    // than one live era for the backend — the cue to suffix the chip
    // apart from another account's same-named window — and always on a
    // superseded era (`accountPrior`: the backend hasn't announced since
    // a newer sign-in), whose chips say "still ‹account›" instead of
    // letting an old era's numbers read as the current sign-in's.
    const account = String(w?.account || '').trim();
    const accountPrior = !!(account && w?.accountPrior);
    push('limit', `limit:${label}`, {
      label,
      usedPct,
      statusWord: limitStatusWord(w?.status, statusSeverity),
      reset,
      resetsAtEpoch: Number(w?.resetsAtEpoch) || 0,
      rolled,
      account,
      accountPrior,
      observedAgo: observedAgoSecs !== null && observedAgoSecs > 120
        ? formatActivityElapsed(observedAgoSecs)
        : '',
      severity,
    }, {
      severity,
      // The countdown ticks in place (cache-ttl pattern): the sig excludes
      // it so the 1 Hz ticker hits the stable-DOM fast path.
      ticking: !!reset,
      sig: `${label}|${usedPct}|${w?.status || ''}|${severity}|${rolled ? 1 : 0}|${account}|${accountPrior ? 1 : 0}`,
    });
  }

  const order = new Map(VITALS_SYMBOL_ORDER.map((key, index) => [key, index]));
  models.sort((a, b) => (order.get(a.key) ?? 99) - (order.get(b.key) ?? 99));

  const worst = models.reduce(
    (acc, m) => (VITALS_SEVERITY_RANK[m.severity] > VITALS_SEVERITY_RANK[acc] ? m.severity : acc),
    ''
  );
  // The culprits behind the verdict, named in plain words — the same
  // models whose severity feeds the dot, so the list can never disagree
  // with the color.
  const culprits = models
    .filter((m) => m.severity === 'warn' || m.severity === 'crit')
    .map((m) => {
      const fact = m.factText || m.text;
      return m.brief || (fact ? `${m.label}: ${fact}` : m.label);
    });
  const healthDef = VITALS_SYMBOLS.health;
  models.unshift({
    id: 'health',
    key: 'health',
    label: healthDef.label,
    priority: healthDef.priority,
    text: '',
    icon: '',
    factText: '',
    severity: worst === 'ok' ? '' : worst,
    tone: worst === 'ok' ? '' : worst,
    elevated: true,
    explainLines: healthDef.explain({ severity: worst, culprits }),
    brief: '',
    action: null,
    ticking: false,
  });
  return models;
}
// VITALS_SYMBOLS_END

const VITALS_GIT_KEYS = new Set([
  'branch', 'dirty', 'divergence', 'parity', 'unpushed', 'primary-unpushed',
]);

// Legacy family segments — the Focus rail (ui2RailTick) and Station rows
// consume these. Thin catalog derivations: same glyph strings, same
// sentences as the chip popovers, so no surface can drift.
function sessionVitalsGitSegment(git) {
  if (!git || typeof git !== 'object') return null;
  const models = vitalsChipModels({ git }, null, '')
    .filter((m) => VITALS_GIT_KEYS.has(m.key));
  if (!models.length) return null;
  return {
    text: models.map((m) => m.text).join(' '),
    titleLines: models.flatMap((m) => m.explainLines),
    conflict: models.some((m) => m.key === 'parity' && m.severity === 'crit'),
  };
}

function sessionVitalsCacheSegment(cache) {
  if (!cache || typeof cache !== 'object') return null;
  const models = vitalsChipModels({ cache }, null, '')
    .filter((m) => m.key === 'cache-hit' || m.key === 'cache-ttl');
  if (!models.length) return null;
  let cls = 'vit-cache';
  const hit = models.find((m) => m.key === 'cache-hit');
  if (hit) cls += hit.tone === 'ok' ? ' cache-ok' : hit.tone === 'warn' ? ' cache-warn' : ' cache-crit';
  const ttl = models.find((m) => m.key === 'cache-ttl');
  if (ttl) cls += ttl.tone === 'crit' ? ' cache-expiring' : ttl.text === '✗' ? ' cache-cold' : '';
  return {
    text: models.map(m => m.key === 'cache-hit' ? m.factText + ' hit'
      : m.ticking ? m.factText + ' left' : 'cold').join(' · '),
    titleLines: models.flatMap((m) => m.explainLines),
    cls,
    ticking: models.some((m) => m.ticking),
  };
}

// The rail gauge shows the most-used window; the tooltip lists them all.
function sessionVitalsLimitsSegment(limits) {
  if (!Array.isArray(limits) || !limits.length) return null;
  const models = vitalsChipModels({ limits }, null, '')
    .filter((m) => m.key === 'limit');
  if (!models.length) return null;
  const severity = models.reduce(
    (acc, m) => (VITALS_SEVERITY_RANK[m.severity] > VITALS_SEVERITY_RANK[acc] ? m.severity : acc),
    ''
  );
  const top = models.reduce((a, b) =>
    (VITALS_SEVERITY_RANK[b.severity] > VITALS_SEVERITY_RANK[a.severity] ? b : a));
  let cls = 'vit-limits';
  if (severity === 'crit') cls += ' limits-crit';
  else if (severity === 'warn') cls += ' limits-warn';
  return {
    text: top.text,
    titleLines: models.flatMap((m) => m.explainLines),
    cls,
    severity: severity === 'ok' ? '' : severity,
  };
}

// The collapsed header's single attention chip: the most severe elevated
// symbol (severity rank, then catalog priority as the tiebreak) speaks
// for the whole set in short grammar; additional attention symbols ride
// as a "+N" count and the pane names every one (the health verdict's
// culprit list). Null while nothing is elevated — quiet when healthy.
function vitalsAttentionSummary(models) {
  const elevated = models.filter((m) => m.key !== 'health' && m.elevated);
  if (!elevated.length) return null;
  const top = elevated.reduce((a, b) => {
    const d = VITALS_SEVERITY_RANK[b.severity] - VITALS_SEVERITY_RANK[a.severity];
    if (d !== 0) return d > 0 ? b : a;
    return (b.priority || 0) > (a.priority || 0) ? b : a;
  });
  const extra = elevated.length - 1;
  return {
    top,
    extra,
    aggregate: extra > 0,
    text: extra > 0 ? `${top.text} +${extra}` : top.text,
    factText: extra > 0 ? `${top.factText || top.text} +${extra}` : (top.factText || top.text),
  };
}

// One aria grammar for the attention chip, shared by the build and the
// 1 Hz in-place ticker so the announced text can never lag the visible
// countdown.
function vitalsAttentionAriaLabel(attention) {
  const top = `${attention.top.label}: ${attention.top.factText || attention.top.text}`;
  return attention.aggregate
    ? `${top}, plus ${attention.extra} more — show all vitals`
    : top;
}

// Renders the chip row; returns true while a cache countdown is live (the
// vitals ticker keeps re-rendering until everything is cold or gone).
//
// Truncation policy: NEVER mid-string ellipsis. Expanded headers wrap the
// chips onto extra lines so nothing is ever cut; collapsed (and minimized)
// headers fold the whole cluster into the pane behind the health dot and
// show at most ONE compact attention chip — the most severe elevated
// symbol plus a "+N" count for the rest (CSS keys off .vit-attn /
// .header-collapsed / .minimized). Severity-first: a red dot's culprit is
// always on screen, in short grammar, never as a full sentence.
// Identity-first amendment (owner ruling 2026-07-22): on a tight compact
// one-liner the attention chip is the member that yields — its text may
// end-ellipsize so the session's id chip + name never crush (the CSS
// compact block in 12-styles-tasks-log.css carries the flex rules).
// Two mount points, one derivation: the health dot (and the compact
// states' single attention chip) renders into win.healthSlot on the
// identity line; every other symbol renders into win.vitals — the quiet
// icon fact line. Chips are icon + glyph-free text (m.icon / m.factText);
// the legacy glyph string (m.text) survives for the rail/Station
// segments and as the factText fallback.
function vitalsChipTextSpan(text) {
  const span = document.createElement('span');
  span.className = 'vit-txt';
  span.textContent = text;
  return span;
}

function renderSessionWindowVitals(win, vitals) {
  if (!win?.vitals) return false;
  const meta = sessionMetadataById.get(win.sessionId) || {};
  const models = vitalsChipModels(vitals ?? meta.vitals ?? null, meta, win.sessionId);
  // health alone means no tracked symbols at all — a verdict about
  // nothing is noise, hide the row entirely.
  if (models.length <= 1) {
    win.vitals.className = 'session-window-vitals hidden';
    win.vitals.replaceChildren();
    win.vitals.removeAttribute('title');
    delete win.vitals.dataset.vitSig;
    if (win.healthSlot) win.healthSlot.replaceChildren();
    return false;
  }
  wireVitalsChipRow(win);
  // Stable-DOM fast path: the 1s countdown ticker must not rebuild the
  // row (replaced buttons detach mid-tap). When only time-derived text
  // moved (cache countdown, activity elapsed/quiet), update those chips'
  // text in place — ticking chips carry a `sig` that excludes it.
  const signature = models
    .map((m) => `${m.id}${m.key === 'cache-ttl' ? (m.text === '✗' ? 'cold' : 'warm') : (m.sig ?? m.text)}${m.tone}${m.elevated ? 1 : 0}`)
    .join('|');
  if (win.vitals.dataset.vitSig === signature) {
    // Every ticking model updates in place by id — cache-ttl, activity,
    // and each limit window's exact reset countdown. The aria-label
    // carries the same countdown text, so it ticks too: a screen reader
    // must never be read a staler countdown than the one on screen.
    const tickingById = new Map(models.filter((m) => m.ticking).map((m) => [m.id, m]));
    if (tickingById.size) {
      for (const chip of win.vitals.querySelectorAll('.vit-chip')) {
        const model = tickingById.get(chip.dataset.chip || '');
        if (!model) continue;
        const factText = model.factText || model.text;
        const txt = chip.querySelector('.vit-txt');
        if (txt) txt.textContent = factText;
        chip.title = model.explainLines[0] || model.label;
        chip.setAttribute('aria-label', factText ? `${model.label}: ${factText}` : model.label);
      }
    }
    // The attention chip mirrors its top model's text (elapsed/quiet
    // countdowns tick) — same in-place update, never a rebuild.
    const attnChip = win.healthSlot?.querySelector('.vit-attn');
    if (attnChip) {
      const attention = vitalsAttentionSummary(models);
      const attnTxt = attnChip.querySelector('.vit-txt');
      if (attention && attnTxt && attnTxt.textContent !== attention.factText) {
        attnTxt.textContent = attention.factText;
        attnChip.setAttribute('aria-label', vitalsAttentionAriaLabel(attention));
      }
    }
    return models.some((m) => m.ticking);
  }
  win.vitals.dataset.vitSig = signature;
  win.vitals.className = 'session-window-vitals';
  win.vitals.setAttribute('role', 'group');
  win.vitals.setAttribute('aria-label', 'Session vitals — select a symbol for its meaning');
  win.vitals.removeAttribute('title');
  const healthNodes = [];
  const nodes = [];
  let foldedWhenCollapsed = 0;
  for (const m of models) {
    const chip = document.createElement('button');
    chip.type = 'button';
    chip.className = 'vit-chip' + (m.key === 'health' ? ' vit-health' : '');
    chip.dataset.chip = m.id;
    if (m.tone) chip.dataset.severity = m.tone;
    const elevated = m.key === 'health' || m.elevated;
    if (elevated) chip.dataset.elevated = '1';
    else foldedWhenCollapsed++;
    const factText = m.factText || m.text;
    if (m.key !== 'health') {
      const iconMarkup = vitalsIconSvg(m.icon);
      if (iconMarkup) chip.insertAdjacentHTML('beforeend', iconMarkup);
      chip.appendChild(vitalsChipTextSpan(factText));
    }
    chip.title = m.explainLines[0] || m.label;
    chip.setAttribute('aria-label', factText ? `${m.label}: ${factText}` : m.label);
    if (m.key === 'health') healthNodes.push(chip);
    else nodes.push(chip);
  }
  // The compact states' single attention chip rides beside the health dot
  // on the identity line (next to the status pill in the collapsed
  // one-liner). Hidden while the header is expanded — the full chips are
  // on screen there.
  const attention = vitalsAttentionSummary(models);
  if (attention) {
    const attn = document.createElement('button');
    attn.type = 'button';
    attn.className = 'vit-chip vit-attn';
    // A lone attention symbol drills straight into its explainer; an
    // aggregated chip opens the pane, whose verdict names every culprit.
    attn.dataset.chip = attention.aggregate ? 'attention' : attention.top.id;
    if (attention.top.severity) attn.dataset.severity = attention.top.severity;
    attn.dataset.elevated = '1';
    const attnIcon = vitalsIconSvg(attention.top.icon);
    if (attnIcon) attn.insertAdjacentHTML('beforeend', attnIcon);
    attn.appendChild(vitalsChipTextSpan(attention.factText));
    attn.title = attention.aggregate
      ? 'Needs attention — show all vitals'
      : (attention.top.explainLines[0] || attention.top.label);
    attn.setAttribute('aria-label', vitalsAttentionAriaLabel(attention));
    healthNodes.push(attn);
  }
  if (foldedWhenCollapsed > 0) {
    const more = document.createElement('button');
    more.type = 'button';
    more.className = 'vit-chip vit-overflow';
    more.dataset.chip = 'overflow';
    more.dataset.elevated = '1';
    more.textContent = `+${foldedWhenCollapsed}`;
    more.title = 'Show all vitals';
    more.setAttribute('aria-label', `${foldedWhenCollapsed} more vitals — show all`);
    nodes.push(more);
  }
  if (win.healthSlot) win.healthSlot.replaceChildren(...healthNodes);
  else nodes.unshift(...healthNodes);
  win.vitals.replaceChildren(...nodes);
  return models.some((m) => m.ticking);
}

// One delegated listener per container (chips are rebuilt every render).
// Chips are buttons, so the header's collapse-on-click guard already
// ignores them — stopPropagation only spares the focus/menu side effects.
function wireVitalsChipRow(win) {
  if (!win?.vitals || win.vitals.dataset.vitWired) return;
  win.vitals.dataset.vitWired = '1';
  const onChipClick = (event) => {
    const chip = event.target.closest?.('.vit-chip');
    if (!chip) return;
    event.preventDefault();
    event.stopPropagation();
    const id = chip.dataset.chip || '';
    if (id === 'health' || id === 'overflow' || id === 'attention') openVitalsGlossary(win.sessionId, chip);
    else openVitalsExplainer(win.sessionId, id, chip);
  };
  win.vitals.addEventListener('click', onChipClick);
  win.healthSlot?.addEventListener('click', onChipClick);
}

// ── Tap-to-explain: popover on fine pointers, bottom sheet on coarse /
// narrow — tooltips are mobile-hostile, so every symbol answers a tap.
function vitalsModelsForSession(sessionId) {
  const sid = String(sessionId || '').trim();
  const meta = sessionMetadataById.get(sid) || {};
  return vitalsChipModels(meta.vitals || null, meta, sid);
}

function vitalsExplainerUsesSheet() {
  return window.matchMedia('(max-width: 720px)').matches
    || window.matchMedia('(pointer: coarse)').matches;
}

function ensureVitalsExplainerHost() {
  let host = document.getElementById('vitals-explainer');
  if (host) return host;
  host = document.createElement('div');
  host.id = 'vitals-explainer';
  host.hidden = true;
  const backdrop = document.createElement('div');
  backdrop.className = 'vx-backdrop';
  backdrop.addEventListener('click', closeVitalsExplainer);
  const panel = document.createElement('div');
  panel.className = 'vx-panel';
  panel.setAttribute('role', 'dialog');
  panel.setAttribute('aria-label', 'Vitals explanation');
  host.appendChild(backdrop);
  host.appendChild(panel);
  document.body.appendChild(host);
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && !host.hidden) closeVitalsExplainer();
  });
  // Capture phase: dismiss on any outside press without racing the
  // chip handlers (a chip tap — vitals or the multi-PR chip — re-opens
  // with fresh content instead).
  document.addEventListener('pointerdown', (event) => {
    if (host.hidden) return;
    if (event.target.closest?.('#vitals-explainer .vx-panel, .vit-chip, .session-window-pr[data-pr-list]')) return;
    closeVitalsExplainer();
  }, true);
  return host;
}

function closeVitalsExplainer() {
  const host = document.getElementById('vitals-explainer');
  if (!host) return;
  host.hidden = true;
  host.classList.remove('sheet', 'popover');
  host._vxTick = null;
  stopVitalsPanelTicker();
}

// ── Live pane ticking. Everything time-derived — the facts-card tokens
// (activity elapsed, cache countdown, limit resets, floated attention
// briefs) and the explainer rows' sentences (plus goal elapsed) — ticks
// while the pane is open: the open panel registers an in-place updater
// (host._vxTick) and this 1 Hz interval drives it. Same doctrine as the
// chip row's stable-DOM fast path: update text nodes in place, never
// rebuild the panel (rebuilds detach buttons mid-tap and reset scroll).
let vitalsPanelTicker = null;

function startVitalsPanelTicker() {
  if (vitalsPanelTicker) return;
  vitalsPanelTicker = setInterval(() => {
    const host = document.getElementById('vitals-explainer');
    if (!host || host.hidden || typeof host._vxTick !== 'function') {
      stopVitalsPanelTicker();
      return;
    }
    // Page Visibility gate only (not the pane's): the panel is a
    // body-level overlay, so it can outlive a keyboard/hash tab switch and
    // stay legitimately on screen — but a backgrounded page has no reader,
    // and each 1 Hz text write still ran style invalidation. The
    // visibilitychange hook below repaints immediately on return.
    if (document.hidden) return;
    try { host._vxTick(); } catch (_) { /* next tick retries */ }
  }, 1000);
}

function stopVitalsPanelTicker() {
  if (!vitalsPanelTicker) return;
  clearInterval(vitalsPanelTicker);
  vitalsPanelTicker = null;
}

// Catch-up for the two body-level overlays whose tickers park on
// document.hidden (the vitals explainer above, the background-task output
// viewer below): on return to a visible page, repaint immediately instead
// of waiting out the current interval — countdown text and output tails
// must never show parked-era values to a reader who just came back.
document.addEventListener('visibilitychange', () => {
  if (document.hidden) return;
  const vx = document.getElementById('vitals-explainer');
  if (vx && !vx.hidden && typeof vx._vxTick === 'function') {
    try { vx._vxTick(); } catch (_) { /* the 1 Hz interval retries */ }
  }
  const bgov = document.getElementById('bg-output-viewer');
  if (bgov && !bgov.hidden && typeof bgov._refresh === 'function') {
    bgov._refresh();
  }
});

// Write-guarded textContent: no-op when the rendered second hasn't
// rolled over, so ticks never churn text nodes (or observers) idly.
function setVxText(el, text) {
  if (el && el.textContent !== text) el.textContent = text;
}

function vxEl(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}

function vxHeader(label) {
  const head = vxEl('div', 'vx-head');
  head.appendChild(vxEl('span', 'vx-title', label));
  return head;
}

function vxActionButton(action) {
  const btn = vxEl('button', 'vx-action', action.label);
  btn.type = 'button';
  btn.addEventListener('click', (event) => {
    event.preventDefault();
    event.stopPropagation();
    closeVitalsExplainer();
    try { action.run(); } catch (_) { /* action surfaces its own errors */ }
  });
  return btn;
}

function presentVitalsPanel(host, panel, anchor) {
  const sheet = vitalsExplainerUsesSheet();
  host.hidden = false;
  host.classList.toggle('sheet', sheet);
  host.classList.toggle('popover', !sheet);
  panel.style.left = '';
  panel.style.top = '';
  if (sheet || !anchor?.getBoundingClientRect) return;
  const rect = anchor.getBoundingClientRect();
  // Measure after content mount, then clamp inside the viewport;
  // prefer below the chip, flip above when there's no room.
  const pw = Math.min(panel.offsetWidth || 320, window.innerWidth - 16);
  const ph = panel.offsetHeight || 160;
  let left = Math.max(8, Math.min(rect.left, window.innerWidth - pw - 8));
  let top = rect.bottom + 6;
  if (top + ph > window.innerHeight - 8) top = Math.max(8, rect.top - ph - 6);
  panel.style.left = `${Math.round(left)}px`;
  panel.style.top = `${Math.round(top)}px`;
}

// Per-symbol taps land in the one pane: the facts card on top, that
// symbol's explainer scrolled into view and briefly highlighted below.
// (The pre-facts-card single-symbol popover is gone — one surface, one
// ticker.)
function openVitalsExplainer(sessionId, chipId, anchor) {
  const model = vitalsModelsForSession(sessionId).find((m) => m.id === chipId);
  openVitalsGlossary(sessionId, anchor, model ? model.id : '');
}

function vxVerdictText(health) {
  return health?.severity === 'crit' ? 'needs attention'
    : health?.severity === 'warn' ? 'worth a look'
    : 'all good';
}

// ── The facts card (pane top): dense atomic tokens, no descriptions.
// Every fact is one nowrap token; lines wrap BETWEEN tokens, never inside
// one — the cure for the narrow value column that broke "main" into
// "mai / n". Pure planners (vitalsFactsCardPlan, vitalsGlossaryRowPlan)
// decide WHAT renders; small DOM builders below render it — the planners
// are what the headless harness exercises.

// Leading-component path truncation: the tail is the informative part, so
// drop LEADING components behind "…" — never a mid-word ellipsis. The
// last component always survives whole.
function vitalsLeadingTruncatedPath(value, budget = 34) {
  const path = String(value || '').trim();
  if (!path || path.length <= budget) return path;
  const sep = path.includes('/') ? '/' : '\\';
  const parts = path.split(/[\\/]+/).filter(Boolean);
  if (!parts.length) return path;
  let tail = parts[parts.length - 1];
  for (let i = parts.length - 2; i >= 0; i--) {
    const next = `${parts[i]}${sep}${tail}`;
    if (`…${sep}${next}`.length > budget) break;
    tail = next;
  }
  return `…${sep}${tail}`;
}

// Children-by-kind tallies, in chip grammar ("5 sub · 1 fork") for the
// card token and in plain words ("5 sub-agents, 1 fork") for the
// explainer sentence. Null when there are no children.
function vitalsChildrenSummary(children) {
  const counts = new Map();
  for (const child of Array.isArray(children) ? children : []) {
    const kind = String(child?.kind || '').trim().toLowerCase() || 'related';
    counts.set(kind, (counts.get(kind) || 0) + 1);
  }
  if (!counts.size) return null;
  const short = Array.from(counts.entries())
    .map(([k, n]) => `${n} ${k === 'subagent' ? 'sub' : k}`)
    .join(' · ');
  const words = Array.from(counts.entries())
    .map(([k, n]) => `${n} ${k === 'subagent' ? `sub-agent${n === 1 ? '' : 's'}` : `${k}${n === 1 ? '' : 's'}`}`)
    .join(', ');
  return { short, words };
}

// Card-token text projection, shared by the builder and the 1 Hz ticker
// so in-place updates can never drift from first render. `chip` is the
// glyph-free fact grammar (m.factText beside its monoline icon — the
// header fact line's vocabulary; the legacy glyph m.text stays a
// rail/Station-only concern); `brief` is attention grammar (a floated
// culprit NAMES itself in plain words); `parity` renders the quiet word —
// a conflict always floats as its brief, so in-line parity is "clean".
function vfcProjectText(proj, model) {
  if (proj === 'verdict') {
    const word = vxVerdictText(model);
    return word.charAt(0).toUpperCase() + word.slice(1);
  }
  if (proj === 'brief') {
    const fact = model.factText || model.text;
    return model.brief || (fact ? `${model.label}: ${fact}` : model.label);
  }
  if (proj === 'parity') {
    return model.severity === 'crit' ? (model.brief || model.factText || model.text) : 'clean';
  }
  return model.factText || model.text || '—';
}

function vfcProjectTone(proj, model) {
  if (proj === 'verdict') {
    return model?.severity === 'warn' || model?.severity === 'crit' ? model.severity : 'ok';
  }
  if (proj === 'brief') return model.severity || model.tone || '';
  return model.tone || '';
}

// The card's line plan: verdict (+ floated attention culprits), live
// activity, session config (model, permissions), the git family composed
// onto one line, cache + limits, then place + relationship. Facts with
// nothing to say render no token — quiet when healthy; missing-but-
// expected copy lives in the explainers, never here. Attention-severity
// models (warn/crit) leave their family line and float next to the
// verdict, tinted, named by their brief. Cosmetic tone (a bypass config,
// an expiring cache) tints in place and never floats — tone ≠ severity.
function vitalsFactsCardPlan(models, meta) {
  const token = (model, proj = 'chip') => ({
    id: model.id,
    anchor: model.id,
    label: model.label,
    proj,
    // The symbol's monoline icon (the header fact line's vocabulary)
    // rides fact projections; the verdict keeps its dot and a floated
    // brief names itself in plain words, so neither carries one.
    icon: proj === 'chip' || proj === 'parity' ? (model.icon || '') : '',
    text: vfcProjectText(proj, model),
    tone: vfcProjectTone(proj, model),
  });
  const health = models.find((m) => m.key === 'health') || null;
  const floated = models.filter((m) => m.key !== 'health'
    && (m.severity === 'warn' || m.severity === 'crit'));
  const floatedIds = new Set(floated.map((m) => m.id));
  const quiet = (key) => models.filter((m) => m.key === key && !floatedIds.has(m.id));
  const lines = [];
  const pushLine = (name, groups) => {
    const kept = groups.filter((g) => g.length);
    if (kept.length) lines.push({ name, groups: kept });
  };
  pushLine('verdict', [
    health ? [{ ...token(health, 'verdict'), anchor: 'health' }] : [],
    floated.map((m) => token(m, 'brief')),
  ]);
  pushLine('activity', [quiet('activity').map((m) => token(m))]);
  pushLine('config', [
    quiet('model').map((m) => token(m)),
    quiet('permissions').map((m) => token(m)),
  ]);
  pushLine('git', [[
    ...quiet('worktree').map((m) => token(m)),
    ...quiet('branch').map((m) => token(m)),
    ...quiet('parity').map((m) => token(m, 'parity')),
    ...quiet('dirty').map((m) => token(m)),
    ...quiet('divergence').map((m) => token(m)),
    ...quiet('unpushed').map((m) => token(m)),
    ...quiet('primary-unpushed').map((m) => token(m)),
  ]]);
  pushLine('resources', [
    [...quiet('cache-hit').map((m) => token(m)), ...quiet('cache-ttl').map((m) => token(m))],
    ...quiet('limit').map((m) => [token(m)]),
  ]);
  const placeGroups = [];
  const projectRoot = String(meta?.projectRoot || '').trim();
  const cwd = String(meta?.cwd || '').trim();
  const placePath = cwd || projectRoot;
  if (placePath) {
    placeGroups.push([{
      id: 'fact:place',
      anchor: cwd ? 'fact:cwd' : 'fact:project',
      label: cwd ? 'Working folder' : 'Project',
      proj: 'place',
      icon: 'folder',
      text: vitalsLeadingTruncatedPath(placePath),
      tone: '',
      copy: placePath,
    }]);
  }
  const kind = String(meta?.relationshipKind || '').trim();
  const parentId = String(meta?.parentId || '').trim();
  const childrenSummary = vitalsChildrenSummary(meta?.children);
  const relationText = kind && parentId
    ? (kind === 'subagent' ? 'sub-agent' : kind)
    : (childrenSummary ? childrenSummary.short : '');
  if (relationText) {
    placeGroups.push([{
      id: 'fact:relationship',
      anchor: 'fact:relationship',
      label: 'Relationship',
      proj: 'relation',
      icon: 'hierarchy',
      text: relationText,
      tone: '',
    }]);
  }
  pushLine('place', placeGroups);
  return { lines };
}

// Card DOM: each token is a real <button> (keyboard + screen reader for
// free); a tap reveals the symbol's explainer below — and for the place
// token also copies the full path. Tokens never wrap internally; the "·"
// separator rides INSIDE the following token, so a wrap can only ever
// happen between whole facts and never strands a separator.
function buildVitalsFactsCard(plan, panel) {
  const card = vxEl('div', 'vfc-card');
  card.setAttribute('role', 'group');
  card.setAttribute('aria-label', 'Session facts — select one for its explanation');
  for (const line of plan.lines) {
    const lineEl = vxEl('div', 'vfc-line');
    lineEl.dataset.vfcLine = line.name;
    for (const group of line.groups) {
      const groupEl = vxEl('div', 'vfc-group');
      group.forEach((tok, index) => {
        const btn = vxEl('button', 'vfc-fact');
        btn.type = 'button';
        btn.dataset.vfcId = tok.id;
        btn.dataset.vfcProj = tok.proj;
        btn.dataset.vfcAnchor = tok.anchor;
        if (tok.tone) btn.dataset.tone = tok.tone;
        if (index > 0) btn.appendChild(vxEl('span', 'vfc-sep', '·'));
        if (tok.proj === 'verdict') btn.appendChild(vxEl('span', 'vfc-dot'));
        if (tok.icon) {
          btn.dataset.vfcIcon = tok.icon;
          const iconMarkup = vitalsIconSvg(tok.icon);
          if (iconMarkup) btn.insertAdjacentHTML('beforeend', iconMarkup);
        }
        btn.appendChild(vxEl('span', 'vfc-text', tok.text));
        btn.setAttribute('aria-label', `${tok.label}: ${tok.text} — show explanation`);
        btn.addEventListener('click', (event) => {
          event.preventDefault();
          event.stopPropagation();
          if (tok.copy) vitalsCopyText(tok.copy);
          vitalsRevealExplainer(panel, tok.anchor);
        });
        groupEl.appendChild(btn);
      });
      lineEl.appendChild(groupEl);
    }
    card.appendChild(lineEl);
  }
  return card;
}

// Scroll the anchored explainer into view inside the pane's own scroll
// region (the card on top never moves) and flash it briefly.
function vitalsRevealExplainer(panel, anchor, behavior = 'smooth') {
  const scroller = panel.querySelector('.vx-scroll');
  if (!scroller) return;
  const target = Array.from(scroller.querySelectorAll('[data-vx-anchor]'))
    .find((row) => row.dataset.vxAnchor === anchor);
  if (!target) return;
  scroller.scrollTo({ top: Math.max(0, target.offsetTop - 6), behavior });
  if (target._vxHiliteTimer) clearTimeout(target._vxHiliteTimer);
  target.classList.remove('hilite');
  void target.offsetWidth; // restart the flash animation
  target.classList.add('hilite');
  target._vxHiliteTimer = setTimeout(() => target.classList.remove('hilite'), 1600);
}

// Full paths in explainer sentences get soft break opportunities at their
// separators, so a wrap lands between components — never mid-word.
function vxPathNode(path) {
  const span = vxEl('span', 'vx-path');
  for (const bit of String(path || '').split(/([\\/])/)) {
    if (!bit) continue;
    span.appendChild(document.createTextNode(bit));
    if (bit === '/' || bit === '\\') span.appendChild(document.createElement('wbr'));
  }
  return span;
}

function vitalsGoalElapsedLine(goal) {
  const elapsed = formatGoalElapsed(currentSessionGoalElapsedSeconds(goal));
  return normalizeGoalStatus(goal.status) === 'active'
    ? `Working on it for ${elapsed} so far.`
    : `Time on it: ${elapsed}.`;
}

// The explainer plan: one row per catalog symbol — present ones with
// their full plain-language sentences (raw vocabulary and unconfirmed-
// provenance honesty lines included), absent ones dimmed with honest
// "not reported" copy: the parity surface. Then the header facts the
// collapsed one-liner folded away (project, working folder,
// relationship, goal). Values live INLINE in the sentences at full width
// — there is no value column, and a sentence never repeats a value shown
// beside it. Pure: DOM rendering is vxExplainerRow's job.
function vitalsGlossaryRowPlan(models, meta, sessionId) {
  const rows = [];
  const health = models.find((m) => m.key === 'health') || null;
  rows.push({
    anchor: 'health',
    label: VITALS_SYMBOLS.health.label,
    lines: health ? health.explainLines.slice() : ['Everything looks good.'],
    absent: false,
    severity: health?.severity || '',
    modelId: 'health',
  });
  // Quiet is not unavailable: a clean repo REPORTS zero dirty files. When
  // the symbol's family has data but this symbol is at rest, say so in
  // its own words; only families the agent never reported read as such.
  const hasGit = models.some((m) => VITALS_GIT_KEYS.has(m.key));
  const hasCache = models.some((m) => m.key === 'cache-hit' || m.key === 'cache-ttl');
  const familyPresent = (key) => (VITALS_GIT_KEYS.has(key) ? hasGit
    : key === 'cache-hit' || key === 'cache-ttl' ? hasCache
    : false);
  // Absent-family wording states who actually owns the reading: git is
  // probed by the daemon from the session's folder (agent-independent);
  // cache and limits come from the agent's provider responses.
  const familyAbsentText = (key) => (VITALS_GIT_KEYS.has(key)
    ? "No git reading for this session — its folder may not be a git project."
    : key === 'cache-hit' || key === 'cache-ttl'
      ? "Nothing measured yet — appears after the agent's first reply."
      : key === 'limit'
        ? 'No usage limits reported by this provider yet.'
        : 'Not reported for this session yet.');
  const addRow = (model, def, label, key) => {
    rows.push(model ? {
      anchor: model.id,
      label: label || def.label,
      lines: model.explainLines.slice(),
      absent: false,
      severity: model.tone || '',
      modelId: model.id,
      action: model.action || null,
      bgTasks: model.key === 'activity',
    } : {
      anchor: `absent:${key}`,
      label: label || def.label,
      lines: [familyPresent(key) && def.quiet ? def.quiet : (def.unavailable || familyAbsentText(key))],
      absent: true,
      severity: '',
    });
  };
  for (const key of VITALS_SYMBOL_ORDER) {
    if (key === 'health') continue;
    if (key === 'limit') {
      const limitModels = models.filter((m) => m.key === 'limit');
      if (!limitModels.length) addRow(null, VITALS_SYMBOLS.limit, 'Rate limits', key);
      // The chip compresses the window name; the pane owns the FULL name.
      for (const m of limitModels) {
        addRow(m, VITALS_SYMBOLS.limit,
          `Rate limit · ${vitalsLimitLabelLong(m.id.slice('limit:'.length))}`, key);
      }
      continue;
    }
    addRow(models.find((m) => m.key === key) || null, VITALS_SYMBOLS[key], undefined, key);
  }
  const projectRoot = String(meta?.projectRoot || '').trim();
  rows.push(projectRoot ? {
    anchor: 'fact:project',
    label: 'Project',
    lines: [{ path: projectRoot, suffix: ' — tap to copy the path.' }],
    absent: false,
    onTap: () => vitalsCopyText(projectRoot),
  } : {
    anchor: 'fact:project',
    label: 'Project',
    lines: ['Project folder not known yet.'],
    absent: true,
  });
  const cwd = String(meta?.cwd || '').trim();
  rows.push(cwd ? {
    anchor: 'fact:cwd',
    label: 'Working folder',
    lines: cwd === projectRoot
      ? ['Same as the project folder — tap to copy the path.']
      : [{ path: cwd, suffix: ' — tap to copy the path.' }],
    absent: false,
    onTap: () => vitalsCopyText(cwd),
  } : {
    anchor: 'fact:cwd',
    label: 'Working folder',
    lines: ['Working folder not known yet.'],
    absent: true,
  });
  const kind = String(meta?.relationshipKind || '').trim();
  const parentId = String(meta?.parentId || '').trim();
  const childrenSummary = vitalsChildrenSummary(meta?.children);
  if (kind && parentId) {
    const kindWord = kind === 'subagent' ? 'sub-agent' : kind;
    const parentIdentity = typeof sessionIdentityParts === 'function'
      ? sessionIdentityParts(parentId) : {};
    const parentLabel = parentIdentity.name || parentIdentity.shortId
      || (typeof shortSessionId === 'function' ? shortSessionId(parentId) : parentId);
    rows.push({
      anchor: 'fact:relationship',
      label: 'Relationship',
      lines: [`A ${kindWord} started by ${parentLabel} — tap to focus that window.`],
      absent: false,
      onTap: () => {
        closeVitalsExplainer();
        if (typeof focusSessionWindow === 'function' && sessionWindows.has(parentId)) {
          focusSessionWindow(parentId);
        }
      },
    });
  } else if (childrenSummary) {
    rows.push({
      anchor: 'fact:relationship',
      label: 'Relationship',
      lines: [`Runs ${childrenSummary.words} alongside this one.`],
      absent: false,
    });
  } else {
    rows.push({
      anchor: 'fact:relationship',
      label: 'Relationship',
      lines: ['Runs on its own — not started by another session.'],
      absent: true,
    });
  }
  const goal = meta?.goal && typeof meta.goal === 'object' ? meta.goal : null;
  if (goal?.objective) {
    const status = normalizeGoalStatus(goal.status);
    rows.push({
      anchor: 'fact:goal',
      label: 'Goal',
      lines: [
        status === 'active' ? goal.objective : `${status} · ${goal.objective}`,
        vitalsGoalElapsedLine(goal),
      ],
      absent: false,
      goalTick: true,
    });
  }
  return rows;
}

// One explainer row: the name, then full-width sentences (every catalog
// explain line renders — nothing is held back for a drill-in). Actions
// are real buttons; whole-row tap is reserved for the folded header
// facts (copy a path, focus the parent) and the sentence SAYS what
// tapping does — no hover-only affordances.
function vxExplainerRow(spec) {
  const row = vxEl('div', `vx-row ${spec.absent ? 'absent' : 'present'}`);
  row.dataset.vxAnchor = spec.anchor;
  if (spec.modelId) row.dataset.vxModel = spec.modelId;
  if (spec.goalTick) row.dataset.vxGoal = '1';
  if (spec.severity) row.dataset.severity = spec.severity;
  const body = vxEl('div', 'vx-body');
  body.appendChild(vxEl('div', 'vx-label', spec.label));
  for (const line of spec.lines) {
    const desc = vxEl('div', 'vx-desc');
    if (line && typeof line === 'object' && line.path) {
      desc.appendChild(vxPathNode(line.path));
      if (line.suffix) desc.appendChild(document.createTextNode(line.suffix));
    } else {
      desc.textContent = String(line ?? '');
    }
    body.appendChild(desc);
  }
  // A symbol may carry one action or several (the model row pairs
  // "Change for this session" with "Copy model id") — each renders as
  // its own button.
  for (const action of Array.isArray(spec.action) ? spec.action : (spec.action ? [spec.action] : [])) {
    body.appendChild(vxActionButton(action));
  }
  row.appendChild(body);
  if (spec.onTap && !spec.absent) {
    row.setAttribute('role', 'button');
    row.tabIndex = 0;
    row.addEventListener('click', spec.onTap);
    row.addEventListener('keydown', (event) => {
      if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); spec.onTap(); }
    });
  }
  return row;
}

// ── Background-task inspector: what a parked (or working) session's
// wire-announced background commands are, and a read-only peek at their
// output. List + tail come from the daemon's task registry
// (`/api/session/{id}/background-tasks[...]`, tunnel twins) — the client
// names task ids, never paths, and tasks without an announced output
// file simply get no peek affordance (wire-first honesty). The section
// appends into `container` (the activity explainer row's body); the
// panel carries the content epoch.
async function appendSessionBackgroundTaskRows(sessionId, panel, container = panel) {
  const sid = String(sessionId || '').trim();
  if (!sid || typeof daemonApi === 'undefined') return;
  const epoch = panel.dataset.vxEpoch;
  let body = null;
  try {
    const resp = await daemonApi.request('api_session_background_tasks', { session_id: sid }, { cache: 'no-store' });
    if (!resp.ok) return;
    body = resp.body;
  } catch (_) {
    return; // absent section, never a broken explainer
  }
  if (panel.dataset.vxEpoch !== epoch || !container.isConnected) return;
  const tasks = Array.isArray(body?.tasks) ? body.tasks : [];
  if (!tasks.length) return;
  const section = vxEl('div', 'vx-bgtasks');
  section.appendChild(vxEl('div', 'vx-bgtasks-title', 'Background tasks'));
  const nowSec = Date.now() / 1000;
  for (const task of tasks) {
    const row = vxEl('div', 'vx-bgtask-row');
    const desc = vxEl('div', 'vx-bgtask-desc', String(task.description || 'background command'));
    desc.title = String(task.description || '');
    const status = String(task.status || '');
    const started = Number(task.startedAtEpoch) || 0;
    const ended = Number(task.endedAtEpoch) || 0;
    // Running rows show elapsed-so-far; finished rows their outcome. A
    // died-with-restart row names the restart that killed it (the wire's
    // `diedCause`) — the honest ending, never a bare status word.
    const diedCause = String(task.diedCause || '').trim();
    const meta = status === 'running'
      ? (started ? `running · ${formatActivityElapsed(nowSec - started)}` : 'running')
      : status === 'died-with-restart' && diedCause
        ? `died with ${diedCause}${started && ended ? ` · after ${formatActivityElapsed(ended - started)}` : ''}`
        : `${status}${started && ended ? ` · ${formatActivityElapsed(ended - started)}` : ''}`;
    row.appendChild(desc);
    row.appendChild(vxEl('span', 'vx-bgtask-meta', meta));
    if (task.hasOutput && task.taskId) {
      const view = vxEl('button', 'vx-bgtask-view', 'View output');
      view.type = 'button';
      view.addEventListener('click', (event) => {
        event.preventDefault();
        event.stopPropagation();
        closeVitalsExplainer();
        openSessionBackgroundTaskOutput(sid, task);
      });
      row.appendChild(view);
    }
    // Kimi exposes native task cancellation. Route it through the existing
    // live thread-action lane so backend lifecycle/auth remains owned by the
    // attached adapter; the registry and this inspector stay data-only.
    if (task.cancellable && task.taskId) {
      const cancel = vxEl('button', 'vx-bgtask-view vx-bgtask-cancel', 'Cancel');
      cancel.type = 'button';
      cancel.addEventListener('click', (event) => {
        event.preventDefault();
        event.stopPropagation();
        cancel.disabled = true;
        cancel.textContent = 'Cancelling…';
        const sent = dispatchCodexThreadAction(
          'task-cancel',
          { task_id: String(task.taskId) },
          sid
        );
        if (!sent) {
          cancel.disabled = false;
          cancel.textContent = 'Cancel';
          return;
        }
        row.querySelector('.vx-bgtask-meta').textContent = 'cancelling…';
      });
      row.appendChild(cancel);
    }
    section.appendChild(row);
  }
  container.appendChild(section);
}

// Read-only output viewer: monospace tail of the task's output file,
// auto-refreshed every ~2s while open and the task still runs. Manual
// close only (button, backdrop, Escape) — never steals focus back.
function ensureBgOutputViewerHost() {
  let host = document.getElementById('bg-output-viewer');
  if (host) return host;
  host = document.createElement('div');
  host.id = 'bg-output-viewer';
  host.hidden = true;
  const backdrop = vxEl('div', 'bgov-backdrop');
  backdrop.addEventListener('click', closeBgOutputViewer);
  const panel = vxEl('div', 'bgov-panel');
  panel.setAttribute('role', 'dialog');
  panel.setAttribute('aria-label', 'Background task output');
  host.appendChild(backdrop);
  host.appendChild(panel);
  document.body.appendChild(host);
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && !host.hidden) closeBgOutputViewer();
  });
  return host;
}

function closeBgOutputViewer() {
  const host = document.getElementById('bg-output-viewer');
  if (!host) return;
  host.hidden = true;
  host._refresh = null;
  if (host._refreshTimer) {
    clearInterval(host._refreshTimer);
    host._refreshTimer = null;
  }
}

function openSessionBackgroundTaskOutput(sessionId, task) {
  const sid = String(sessionId || '').trim();
  const taskId = String(task?.taskId || '').trim();
  if (!sid || !taskId || typeof daemonApi === 'undefined') return;
  const host = ensureBgOutputViewerHost();
  const panel = host.querySelector('.bgov-panel');
  if (host._refreshTimer) {
    clearInterval(host._refreshTimer);
    host._refreshTimer = null;
  }

  const head = vxEl('div', 'bgov-head');
  const title = vxEl('span', 'bgov-title', String(task?.description || 'Background task output'));
  title.title = String(task?.description || '');
  const statusChip = vxEl('span', 'bgov-status', String(task?.status || ''));
  const close = vxEl('button', 'bgov-close', '✕');
  close.type = 'button';
  close.setAttribute('aria-label', 'Close output viewer');
  close.addEventListener('click', closeBgOutputViewer);
  head.appendChild(title);
  head.appendChild(statusChip);
  head.appendChild(close);
  const note = vxEl('div', 'bgov-note', 'Loading output…');
  const pre = vxEl('pre', 'bgov-pre', '');
  panel.replaceChildren(head, note, pre);
  host.hidden = false;

  const refresh = async () => {
    // Backgrounded page: the 2 s tail poll exists only to paint this
    // panel, so park the request and the writes together (the interval
    // stays armed and no-ops). The visibilitychange catch-up near
    // startVitalsPanelTicker repaints — and re-observes a finished task —
    // immediately on return.
    if (document.hidden) return;
    let body = null;
    try {
      const resp = await daemonApi.request(
        'api_session_background_task_output',
        { session_id: sid, task_id: taskId, tail_kb: 64 },
        { cache: 'no-store' }
      );
      if (!resp.ok) throw new Error(resp?.body?.error || 'output unavailable');
      body = resp.body;
    } catch (err) {
      if (host.hidden) return;
      note.textContent = `Output unavailable: ${err?.message || err}`;
      return;
    }
    if (host.hidden) return;
    const status = String(body?.status || '');
    statusChip.textContent = status;
    const shownKb = Math.round(String(body?.content || '').length / 1024);
    const totalKb = Math.round((Number(body?.sizeBytes) || 0) / 1024);
    note.textContent = body?.truncated
      ? `Read-only · last ${shownKb} KB of ${totalKb} KB (earlier output not shown)`
      : `Read-only · ${totalKb} KB`;
    // Keep the tail in view across refreshes unless the reader scrolled
    // up to study earlier output.
    const pinned = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 24;
    pre.textContent = String(body?.content || '');
    if (pinned) pre.scrollTop = pre.scrollHeight;
    // A finished task's file no longer moves: stop polling.
    if (status !== 'running' && host._refreshTimer) {
      clearInterval(host._refreshTimer);
      host._refreshTimer = null;
    }
  };
  refresh();
  host._refresh = refresh;
  host._refreshTimer = setInterval(refresh, 2000);
}

// The vitals pane: FACTS FIRST — a dense card of atomic tokens on top
// (always fully visible, never scrolls, no descriptions), the plain-
// language explainers below in their own scroll region. The card answers
// "what is the state" in one glance; the explainers stay the parity
// surface: EVERY catalog symbol listed, honest "not reported"
// degradation, full sentences with the values inline. Tapping a card
// fact reveals its explainer. The health dot, the overflow chip, the
// attention chip, and every per-symbol chip all land here.
function openVitalsGlossary(sessionId, anchor, focusId = '') {
  const models = vitalsModelsForSession(sessionId);
  const meta = sessionMetadataById.get(String(sessionId || '').trim()) || {};
  const host = ensureVitalsExplainerHost();
  const panel = host.querySelector('.vx-panel');
  // Shared host: restore this surface's label (the PR-list panel relabels).
  panel.setAttribute('aria-label', 'Vitals explanation');
  // Content epoch: async enrichers (the background-task rows) must not
  // append to a panel that has since shown something else.
  panel.dataset.vxEpoch = String((Number(panel.dataset.vxEpoch) || 0) + 1);
  const card = buildVitalsFactsCard(vitalsFactsCardPlan(models, meta), panel);
  const scroller = vxEl('div', 'vx-scroll');
  let activityBody = null;
  for (const spec of vitalsGlossaryRowPlan(models, meta, sessionId)) {
    const row = vxExplainerRow(spec);
    if (spec.bgTasks) activityBody = row.querySelector('.vx-body');
    scroller.appendChild(row);
  }
  panel.replaceChildren(vxHeader('Session vitals'), card, scroller);
  // The model-activity explainer additionally lists the session's
  // background tasks (live from the daemon's task registry) with a
  // per-task output peek — additive: absent on fetch failure or when
  // nothing was announced.
  if (activityBody) appendSessionBackgroundTaskRows(sessionId, panel, activityBody);
  presentVitalsPanel(host, panel, anchor);
  if (focusId) vitalsRevealExplainer(panel, focusId, 'auto');
  // Everything time-derived ticks in place while the pane is open — card
  // tokens (elapsed, countdowns, resets, floated briefs) and each
  // explainer row's sentences, plus the goal row's elapsed line — via
  // the one panel ticker. Text nodes update in place; structure (which
  // tokens and rows exist, float membership) is fixed per open: state
  // flips settle on the next open or vitals re-render, never mid-tick.
  host._vxTick = () => {
    const fresh = vitalsModelsForSession(sessionId);
    const byId = new Map(fresh.map((m) => [m.id, m]));
    for (const btn of panel.querySelectorAll('[data-vfc-id]')) {
      const proj = btn.dataset.vfcProj || 'chip';
      if (proj === 'place' || proj === 'relation') continue;
      const m = byId.get(btn.dataset.vfcId);
      if (!m) continue;
      setVxText(btn.querySelector('.vfc-text'), vfcProjectText(proj, m));
      const tone = vfcProjectTone(proj, m);
      if ((btn.dataset.tone || '') !== tone) {
        if (tone) btn.dataset.tone = tone;
        else delete btn.dataset.tone;
      }
      // A state-dependent icon (the activity token) follows its text: swap
      // the small svg in place — never a token rebuild.
      const icon = proj === 'chip' || proj === 'parity' ? (m.icon || '') : '';
      if ((btn.dataset.vfcIcon || '') !== icon) {
        if (icon) btn.dataset.vfcIcon = icon;
        else delete btn.dataset.vfcIcon;
        btn.querySelector('.vit-icon')?.remove();
        const iconMarkup = vitalsIconSvg(icon);
        const txt = btn.querySelector('.vfc-text');
        if (iconMarkup && txt) txt.insertAdjacentHTML('beforebegin', iconMarkup);
      }
    }
    for (const row of panel.querySelectorAll('[data-vx-model]')) {
      const m = byId.get(row.dataset.vxModel);
      if (!m) continue;
      const descs = row.querySelectorAll('.vx-desc');
      if (descs.length === m.explainLines.length) {
        m.explainLines.forEach((line, i) => setVxText(descs[i], line));
      }
      const tone = m.key === 'health' ? (m.severity || '') : (m.tone || '');
      if ((row.dataset.severity || '') !== tone) {
        if (tone) row.dataset.severity = tone;
        else delete row.dataset.severity;
      }
    }
    const goalRow = panel.querySelector('[data-vx-goal]');
    if (goalRow) {
      const goal = (sessionMetadataById.get(String(sessionId || '').trim()) || {}).goal;
      if (goal?.objective) {
        const descs = goalRow.querySelectorAll('.vx-desc');
        if (descs.length === 2) setVxText(descs[1], vitalsGoalElapsedLine(goal));
      }
    }
  };
  startVitalsPanelTicker();
}

function vitalsCopyText(text) {
  const value = String(text || '');
  const done = () => {
    if (typeof showControlToast === 'function') showControlToast('info', 'Copied');
  };
  if (navigator.clipboard?.writeText) {
    navigator.clipboard.writeText(value).then(done).catch(() => {});
    return;
  }
  const scratch = document.createElement('textarea');
  scratch.value = value;
  document.body.appendChild(scratch);
  scratch.select();
  try { document.execCommand('copy'); done(); } catch (_) {}
  scratch.remove();
}

function vitalsOpenChangesTab(sessionId) {
  // The Changes tab targets the CURRENT session — focus the chip's
  // session first so the tab shows the checkout the chip counted, not
  // whichever session happened to be current.
  const sid = String(sessionId || '').trim();
  if (sid && sid !== currentSessionFullId && typeof focusSessionWindow === 'function') {
    focusSessionWindow(sid);
  }
  const btn = document.querySelector('#activity-subtabs [data-activity-tab="changes"]');
  if (btn) btn.click();
}

// Vitals arrive keyed to the wrapper/log id and fan out through the
// identity group AS CACHED AT ARRIVAL (applySessionVitals). A window
// keyed by the backend-native id from birth missed every emission sent
// before the SessionIdentity linkage landed — and the change-only hub
// sends nothing again until something changes. Called from
// applySessionIdentity the moment the linkage is recorded. Sections that
// accumulated under different ids pre-linkage (git under the wrapper,
// usage under the native id) union here rather than first-found-wins.
function refanSessionVitalsForIdentityGroup(sessionId) {
  const ids = sessionGoalUpdateIds(sessionId);
  let union = null;
  let latestLimits;
  let limitsSequence = -1;
  for (const id of ids) {
    const meta = sessionMetadataById.get(id) || {};
    const cached = meta.vitals;
    if (cached) union = mergeSessionVitals(cached, union);
    if (Array.isArray(cached?.limits) && (meta.vitalsLimitsSequence || 0) >= limitsSequence) {
      latestLimits = cached.limits;
      limitsSequence = meta.vitalsLimitsSequence || 0;
    }
  }
  if (!union) return;
  // An explicit clear is a complete limits snapshot, including when it
  // arrived before the wrapper/native identity relationship was known.
  if (latestLimits) union.limits = latestLimits;
  for (const id of ids) {
    const meta = sessionMetadataById.get(id) || {};
    sessionMetadataById.set(id, {
      ...meta, vitals: union,
      ...(limitsSequence >= 0 ? { vitalsLimitsSequence: limitsSequence } : {}),
    });
    if (sessionWindows.has(id)) {
      renderSessionWindowVitals(sessionWindows.get(id), union);
    }
  }
  maybeAlertLimitTransitions(sessionId, latestLimits, { replay: true });
  refreshSessionVitalsTicker();
}

// QA readback (window.qa convention): the chip models a session renders
// and the facts-card plan the pane composes, serializable — e2e probes
// assert backend parity on these. vitalsApply is the injection twin
// (sessionWindowSweeps.build's convention): it routes a synthetic
// session_vitals event through the real applySessionVitals lane so
// harness probes can render real chips and click through to the pane;
// prPublishedApply does the same for session_pr_published, so probes can
// render the PR chip and its list panel. publishedPrs is its readback.
window.qa = Object.assign(window.qa || {}, {
  vitalsApply: (evt) => {
    applySessionVitals(evt || {});
    return true;
  },
  prPublishedApply: (evt) => {
    applySessionPrPublished(evt || {});
    return true;
  },
  publishedPrs: (sessionId) => sessionPublishedPrList(sessionId),
  vitalsChips: (sessionId) => vitalsModelsForSession(sessionId).map((m) => ({
    id: m.id,
    key: m.key,
    text: m.text,
    severity: m.severity,
    tone: m.tone,
    elevated: m.key === 'health' || m.elevated,
    ticking: m.ticking,
  })),
  vitalsFactsCard: (sessionId) => {
    const sid = String(sessionId || '').trim();
    const meta = sessionMetadataById.get(sid) || {};
    return vitalsFactsCardPlan(vitalsModelsForSession(sid), meta).lines.map((line) => ({
      name: line.name,
      groups: line.groups.map((group) => group.map(({ id, anchor, proj, icon, text, tone }) => ({
        id, anchor, proj, icon, text, tone,
      }))),
    }));
  },
  // Terminal-note pointer readback: the affordance plan the note renders
  // for a window — {kind:'here'} prose on the same-window fold,
  // {kind:'link'} on a cross-window target, never a dead link.
  terminalNotePlan: (sessionId) => {
    const sid = String(sessionId || '').trim();
    const statement = sessionWindowTerminalStatement(sid);
    if (!statement) return null;
    const win = sessionWindows.get(sid) || null;
    const sameWindow = !!win
      && sessionWindowContinuationTargetIsThisWindow(win, sid, statement.continuedAs);
    return {
      text: statement.text,
      sameWindow,
      pointer: sessionWindowContinuationPlan(
        statement.continuedAs,
        sameWindow,
        sessionWindowContinuationStateText(statement.continuedAs),
      ),
    };
  },
});

// The vitals conflict chip opens the same worktree finish/merge card the
// session-lifecycle flow renders (54-session-lifecycle.js — called by
// name at event time, never edited here). The card is normally gated by
// worktreeFinishCardDismissed; an explicit click re-requests it, so drop
// the dismissal first. When no worktree linkage resolves, fall back to
// routing to Sessions → Worktrees.
function openSessionWorktreeMergeCard(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const fallbackToWorktreesTab = () => {
    const branch = (sessionMetadataById.get(sid) || {}).worktree?.branch || '';
    if (typeof routeTo === 'function') routeTo('sessions', 'worktrees');
    if (typeof showControlToast === 'function') {
      showControlToast('info', branch
        ? `Worktree card unavailable — find branch ${branch} under Sessions → Worktrees`
        : 'Worktree card unavailable — see Sessions → Worktrees');
    }
  };
  const open = () => {
    const win = sessionWindows.get(sid);
    if (!win) {
      fallbackToWorktreesTab();
      return;
    }
    if (win.minimized && typeof setSessionWindowMinimized === 'function') {
      // Explicit open of the finish card: record the restore so the
      // done-subagent auto-minimize rule doesn't re-collapse the window
      // (and its card) on the next phase/metadata application.
      win.userRestoredWhileDone = true;
      win.autoMinimized = false;
      setSessionWindowMinimized(sid, false);
    }
    try { worktreeFinishCardDismissed.delete(sid); } catch (_) {}
    maybeShowWorktreeFinishCard(sid);
    sessionWindows.get(sid)?.worktreeCard?.scrollIntoView?.({ block: 'nearest' });
  };
  if (typeof maybeShowWorktreeFinishCard !== 'function' ||
      typeof hydrateSessionWorktreeFinishInfo !== 'function') {
    fallbackToWorktreesTab();
    return;
  }
  Promise.resolve(hydrateSessionWorktreeFinishInfo(sid))
    .then(info => { if (info) open(); else fallbackToWorktreesTab(); })
    .catch(() => fallbackToWorktreesTab());
}

// One toast (plus a browser notification when permission is already
// granted and the tab is hidden) per idle period, keyed by the activity
// anchor — new provider activity re-arms it. Fires only while there is
// still time to act, never after the cache went cold.
function maybeAlertCacheExpiry(sid, win, vitals) {
  const cache = vitals && typeof vitals === 'object' ? vitals.cache : null;
  if (!cache) return;
  const remaining = sessionCacheCountdownSeconds(cache);
  if (remaining === null || remaining <= 0 || remaining > 60) return;
  const key = String(cache.lastActivityEpoch);
  if (sessionCacheExpiryAlerts.get(sid) === key) return;
  sessionCacheExpiryAlerts.set(sid, key);
  if (sessionCacheExpiryAlerts.size > 200) {
    sessionCacheExpiryAlerts.delete(sessionCacheExpiryAlerts.keys().next().value);
  }
  const identity = sessionIdentityParts(sid);
  const label = identity.name || identity.shortId || 'session';
  const text = `Prompt cache for ${label} expires in ${formatCacheCountdown(remaining)} — a follow-up now reuses it`;
  showCacheExpiryToast(sid, text);
  if (typeof Notification !== 'undefined' && Notification.permission === 'granted' && document.hidden) {
    try { new Notification('Intendant', { body: text }); } catch (_) { /* notification blocked */ }
  }
}

// Minimal keep-warm follow-up to a specific session, mirroring
// dispatchTaskText's start_task path (follow-up bookkeeping included) but
// pinned to the alerted session instead of the resolved prompt target.
// Deliberately spends one small model call — only ever sent on an
// explicit user click.
function sendCacheKeepWarmPing(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid || !sessionWindows.has(sid)) return false;
  const text = 'ack (cache keep-warm)';
  const id = nextFollowUpId();
  const msg = { action: 'start_task', task: text, session_id: sid, follow_up_id: id };
  rememberPendingFollowUp(id, { sessionId: sid, text, direct: false, attachments: [] });
  onSteerStatusUpdate(id, text, 'pending', null, { sessionId: sid });
  if (!dispatchSessionControlMsg(msg)) return false;
  markSessionWindowPendingActive(sid);
  return true;
}

// Cache-expiry toast with an inline action. Mirrors showControlToast's
// DOM contract (single .control-toast, same host selection) because the
// shared helper is text-only; longer lifetime than the default 4.5s since
// this toast carries a button and references a sub-minute window.
function showCacheExpiryToast(sid, text) {
  const controlBody = document.querySelector('#activity-control-pane .control-pane-body');
  const host = controlBody && controlBody.offsetParent !== null ? controlBody : document.body;
  if (!host) return;
  host.querySelector('.control-toast')?.remove();
  const toast = document.createElement('div');
  toast.className = 'control-toast info';
  if (host === document.body) toast.classList.add('global-command-toast');
  const label = document.createElement('span');
  label.textContent = text;
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'ui-btn';
  btn.textContent = 'Send keep-warm ping';
  btn.style.marginLeft = '0.6em';
  btn.addEventListener('click', (ev) => {
    ev.preventDefault();
    ev.stopPropagation();
    toast.remove();
    if (sendCacheKeepWarmPing(sid)) {
      showControlToast('info', `Keep-warm ping sent to ${shortSessionId(sid)}`);
    } else {
      showControlToast('error', 'Keep-warm ping could not be sent');
    }
  });
  toast.appendChild(label);
  toast.appendChild(btn);
  host.appendChild(toast);
  setTimeout(() => { if (toast.parentNode) toast.remove(); }, 12000);
}

// ── Rate-limit status escalation alerts ─────────────────────────────
// The chip row is the continuous surface for limit state; this layer adds
// ONE attention-grabbing toast per live escalation (ok → warning,
// → limited), so the first warning is never missable. Anti-spam is
// layered: the daemon logs transitions only, per-session/per-window
// severity tracking alerts once per escalation until recovery re-arms it,
// first observation of a session seeds silently (no toast parade on page
// load), and near-simultaneous escalations coalesce into one toast with a
// cooldown between flushes (one account limit warns many sessions at
// once).
const LIMIT_ALERT_DEBOUNCE_MS = 2000;
const LIMIT_ALERT_COOLDOWN_MS = 30000;

function maybeAlertLimitTransitions(sid, limits, { replay = false } = {}) {
  if (!Array.isArray(limits)) return;
  const ids = sessionGoalUpdateIds(sid);
  const previous = ids.map(id => sessionLimitStatusSeen.get(id)).filter(Boolean);
  const firstObservation = !previous.length;
  const seen = new Map();
  const escalations = [];
  for (const w of limits) {
    const label = String(w?.label || '').trim() || 'window';
    // Same rolled-aware derivation as the chip: a stale pre-reset status
    // neither alerts nor blocks the re-arm, so the toast and the chip can
    // never disagree about a window.
    const severity = effectiveLimitSeverity(w);
    const prevRank = Math.max(0, ...previous.map(state => VITALS_SEVERITY_RANK[state.get(label) || '']));
    seen.set(label, severity);
    if (replay || firstObservation) continue;
    if (VITALS_SEVERITY_RANK[severity] <= prevRank) continue;
    escalations.push({
      severity,
      label,
      status: String(w?.status || ''),
      resetsAtEpoch: Number(w?.resetsAtEpoch) || 0,
    });
  }
  for (const id of ids) {
    // Keep an empty map after a clear: the next genuine API limit is a
    // new escalation, not a silently seeded first observation. Aliases
    // share this map so switching event IDs cannot duplicate an alert.
    sessionLimitStatusSeen.set(id, seen);
    const pending = pendingLimitAlerts.get(id);
    if (pending && (!seen.has(pending.label)
      || VITALS_SEVERITY_RANK[seen.get(pending.label)] < VITALS_SEVERITY_RANK[pending.severity])) {
      pendingLimitAlerts.delete(id);
    }
  }
  while (sessionLimitStatusSeen.size > 200) {
    sessionLimitStatusSeen.delete(sessionLimitStatusSeen.keys().next().value);
  }
  const alertId = ids.find(id => pendingLimitAlerts.has(id)) || sid;
  for (const entry of escalations) queueLimitAlert(alertId, entry);
  reconcileLimitStatusToast();
}

function queueLimitAlert(sid, entry) {
  const existing = pendingLimitAlerts.get(sid);
  if (!existing || VITALS_SEVERITY_RANK[entry.severity] >= VITALS_SEVERITY_RANK[existing.severity]) {
    pendingLimitAlerts.set(sid, entry);
  }
  if (limitAlertFlushTimer) return;
  const now = Date.now();
  const delay = Math.max(LIMIT_ALERT_DEBOUNCE_MS, lastLimitAlertFlushMs + LIMIT_ALERT_COOLDOWN_MS - now);
  limitAlertFlushTimer = setTimeout(flushLimitAlerts, delay);
}

function flushLimitAlerts() {
  limitAlertFlushTimer = null;
  const entries = currentLimitAlertEntries(Array.from(pendingLimitAlerts, ([sid, entry]) => ({ sid, ...entry })));
  pendingLimitAlerts.clear();
  if (!entries.length) return;
  lastLimitAlertFlushMs = Date.now();
  const anyCrit = entries.some((e) => e.severity === 'crit');
  const text = limitAlertText(entries);
  showLimitStatusToast(entries, text, anyCrit);
  if (typeof Notification !== 'undefined' && Notification.permission === 'granted' && document.hidden) {
    try { new Notification('Intendant', { body: text }); } catch (_) { /* notification blocked */ }
  }
}

// Recheck actual windows at delivery time: the cooldown may span a
// reset, a billing change, or an identity link that superseded a window.
function currentLimitAlertEntries(entries) {
  const current = [];
  for (const entry of entries) {
    const limits = sessionMetadataById.get(entry.sid)?.vitals?.limits;
    const window = Array.isArray(limits)
      ? limits.find(w => (String(w?.label || '').trim() || 'window') === entry.label)
      : null;
    if (!window) continue;
    const severity = effectiveLimitSeverity(window);
    if (!VITALS_SEVERITY_RANK[severity]
      || VITALS_SEVERITY_RANK[severity] < VITALS_SEVERITY_RANK[entry.severity]) continue;
    current.push({
      ...entry, severity, status: String(window.status || ''),
      resetsAtEpoch: Number(window.resetsAtEpoch) || 0,
    });
  }
  current.sort((a, b) => VITALS_SEVERITY_RANK[b.severity] - VITALS_SEVERITY_RANK[a.severity]);
  const seenIds = new Set();
  return current.filter(entry => {
    const ids = sessionGoalUpdateIds(entry.sid);
    if (ids.some(id => seenIds.has(id))) return false;
    for (const id of ids) seenIds.add(id);
    return true;
  });
}

function limitAlertText(entries) {
  const anyCrit = entries.some((e) => e.severity === 'crit');
  const lineFor = (e) => {
    const identity = sessionIdentityParts(e.sid);
    const name = identity.name || identity.shortId || 'session';
    const backend = String((sessionMetadataById.get(e.sid) || {}).source_label || '').trim();
    const windowName = `${backend ? `${backend} ` : ''}${vitalsLimitLabelLong(e.label)}`;
    const reset = e.resetsAtEpoch ? formatLimitReset(e.resetsAtEpoch) : '';
    return e.severity === 'crit'
      ? `${name} hit its ${windowName} usage limit${reset ? ` — resumes in ~${reset}` : ''}`
      : `${name} is approaching its ${windowName} usage limit${reset ? ` — resets in ~${reset}` : ''}`;
  };
  const glyph = anyCrit ? '⛔' : '⚠';
  return entries.length === 1
    ? `${glyph} ${lineFor(entries[0])}`
    : `${glyph} ${entries.length} sessions ${anyCrit ? 'hit or are near' : 'are approaching'} provider usage limits`;
}

function reconcileLimitStatusToast() {
  if (!activeLimitStatusToast?.toast.parentNode) {
    activeLimitStatusToast = null;
    return;
  }
  const entries = currentLimitAlertEntries(activeLimitStatusToast.entries);
  if (!entries.length) {
    activeLimitStatusToast.toast.remove();
    activeLimitStatusToast = null;
  } else if (JSON.stringify(entries) !== JSON.stringify(activeLimitStatusToast.entries)) {
    showLimitStatusToast(entries, limitAlertText(entries), entries.some(e => e.severity === 'crit'));
  }
}

// Limit toast: mirrors showCacheExpiryToast's DOM contract (single
// .control-toast, same host selection). Dismissible, and it routes to the
// affected session — coalesced alerts route to the Sessions tab and name
// every session in the tooltip.
function showLimitStatusToast(entries, text, crit) {
  const controlBody = document.querySelector('#activity-control-pane .control-pane-body');
  const host = controlBody && controlBody.offsetParent !== null ? controlBody : document.body;
  if (!host) return;
  // The active pane may have changed since the previous limit toast.
  // Retire that exact element even when its replacement has a new host.
  activeLimitStatusToast?.toast.remove();
  host.querySelector('.control-toast')?.remove();
  const toast = document.createElement('div');
  toast.className = `control-toast ${crit ? 'error' : 'warn'}`;
  if (host === document.body) toast.classList.add('global-command-toast');
  const label = document.createElement('span');
  label.textContent = text;
  toast.appendChild(label);
  const single = entries.length === 1 ? entries[0] : null;
  const open = document.createElement('button');
  open.type = 'button';
  open.className = 'ui-btn';
  open.textContent = single ? 'Open session' : 'Show sessions';
  open.style.marginLeft = '0.6em';
  open.addEventListener('click', (ev) => {
    ev.preventDefault();
    ev.stopPropagation();
    toast.remove();
    if (typeof routeTo === 'function') routeTo('sessions');
    if (single && typeof focusSessionWindow === 'function') {
      focusSessionWindow(single.sid);
      sessionWindows.get(single.sid)?.el?.scrollIntoView?.({ block: 'nearest' });
    }
  });
  toast.appendChild(open);
  const dismiss = document.createElement('button');
  dismiss.type = 'button';
  dismiss.className = 'ui-btn';
  dismiss.textContent = '×';
  dismiss.setAttribute('aria-label', 'Dismiss');
  dismiss.style.marginLeft = '0.4em';
  dismiss.addEventListener('click', (ev) => {
    ev.preventDefault();
    ev.stopPropagation();
    toast.remove();
  });
  toast.appendChild(dismiss);
  if (entries.length > 1) {
    toast.title = entries.map(lineForLimitEntryTitle).join('\n');
  }
  host.appendChild(toast);
  activeLimitStatusToast = { toast, entries };
  setTimeout(() => { if (toast.parentNode) toast.remove(); }, 14000);
}

// Tooltip line for one coalesced limit alert (the toast body only counts).
function lineForLimitEntryTitle(e) {
  const identity = sessionIdentityParts(e.sid);
  const name = identity.name || identity.shortId || 'session';
  const reset = e.resetsAtEpoch ? formatLimitReset(e.resetsAtEpoch) : '';
  const verb = e.severity === 'crit' ? 'hit' : 'is approaching';
  return `${name} ${verb} its ${vitalsLimitLabelLong(e.label)} limit${reset ? ` (~${reset})` : ''}`;
}

// Cheap per-tick predicate: does this session's vitals row need a 1 Hz
// repaint at all? True for the warm-cache countdown, a live activity
// state, and any rate-limit window with a future reset epoch (its exact
// countdown ticks every second — percentage-bearing windows included).
// Everything else changes only on real vitals/metadata events, which
// re-render directly — so the ticker no longer rebuilds every window's
// full chip-model array each second just to hit the stable-DOM fast path.
function sessionVitalsNeedsTick(vitals) {
  if (!vitals || typeof vitals !== 'object') return false;
  // A live activity state ticks: elapsed counts up and the stalled
  // degradation is purely time-derived.
  if (deriveSessionActivity(vitals.activity)) return true;
  const remaining = sessionCacheCountdownSeconds(vitals.cache);
  if (remaining !== null && remaining > 0) return true;
  const limits = Array.isArray(vitals.limits) ? vitals.limits : [];
  return limits.some((w) => Number(w?.resetsAtEpoch) > Date.now() / 1000);
}

function refreshSessionVitalsTicker() {
  reconcileLimitStatusToast();
  // Pane gate: with the Activity tab parked (another tab active, or the
  // page backgrounded) the countdown repaints wrote textContent into a
  // display:none subtree every second, and each write still ran style
  // invalidation (the `:has()` before-mutation walk). While parked, the
  // tick keeps its non-UI duties — the arm/disarm schedule math and the
  // cache-expiry alert, which matters MOST when the user is not watching
  // (it posts the toast/Notification) — and skips only the DOM writes,
  // deferring ONE full repaint that flushPaneRenders runs synchronously
  // on pane re-entry. win.vitalsNeededTick deliberately stays untouched
  // while parked so the trailing settle render still happens on re-entry.
  const visible = paneIsVisible('activity');
  let ticking = false;
  for (const [sid, win] of sessionWindows) {
    const vitals = (sessionMetadataById.get(sid) || {}).vitals || null;
    const needsTick = sessionVitalsNeedsTick(vitals);
    // One trailing render after ticking stops (win.vitalsNeededTick holds
    // the previous pass's verdict) settles the row — the cache chip flips
    // to its cold glyph and a passed limit-reset drops its "↻~Xm" text —
    // instead of freezing mid-count.
    if (!needsTick && !win.vitalsNeededTick) continue;
    // Arm from the predicate, not the render result: the render reports
    // only cache-ttl models as ticking, which left percentless limit-reset
    // countdowns frozen because nothing kept the interval alive for them.
    if (needsTick) ticking = true;
    maybeAlertCacheExpiry(sid, win, vitals);
    if (!visible) continue;
    win.vitalsNeededTick = needsTick;
    renderSessionWindowVitals(win, vitals);
    // The stalled degradation is purely time-derived — let the status
    // pill follow the derived state (no-op unless the state flipped).
    maybeRefreshSessionWindowActivityPill(sid, win, vitals);
  }
  if (!visible) {
    renderOrDefer('activity', 'session-vitals-tick', refreshSessionVitalsTicker);
  }
  if (ticking && !sessionVitalsTicker) {
    sessionVitalsTicker = setInterval(refreshSessionVitalsTicker, 1000);
  } else if (!ticking && sessionVitalsTicker) {
    clearInterval(sessionVitalsTicker);
    sessionVitalsTicker = null;
  }
}

function normalizeSessionVitals(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const src = raw.vitals && typeof raw.vitals === 'object' ? raw.vitals : raw;
  const git = src.git && typeof src.git === 'object' ? src.git : null;
  const cache = src.cache && typeof src.cache === 'object' ? src.cache : null;
  const limits = Array.isArray(src.limits) ? src.limits : undefined;
  const activity = src.activity && typeof src.activity === 'object' ? src.activity : null;
  const config = src.config && typeof src.config === 'object' ? src.config : null;
  const context = src.context && typeof src.context === 'object' ? src.context : null;
  if (!git && !cache && !limits && !activity && !config && !context) return null;
  return { git, cache, limits, activity, config, context };
}

// Merge an arriving vitals snapshot over what a session already has. A
// missing section means "this emission's producer doesn't own it", not
// "the section went away": the daemon folds identity groups server-side
// now, but replayed logs and older daemons still emit git and cache
// under different ids of one session — wholesale overwrite made them
// blank each other (last writer won; the git family read "not reported"
// on every supervised session, 2026-07-15).
function mergeSessionVitals(incoming, existing) {
  if (!incoming) return existing || null;
  if (!existing) return incoming;
  return {
    git: incoming.git || existing.git || null,
    cache: incoming.cache || existing.cache || null,
    limits: Array.isArray(incoming.limits) ? incoming.limits : existing.limits,
    activity: incoming.activity || existing.activity || null,
    config: incoming.config || existing.config || null,
    context: incoming.context || existing.context || null,
  };
}

function applySessionVitals(raw = {}, options = {}) {
  const data = raw?.data && typeof raw.data === 'object' ? raw.data : raw;
  const sid = String(data?.session_id || data?.sessionId || '').trim();
  if (!sid) return;
  const vitals = normalizeSessionVitals(data);
  if (!vitals) return;
  const limitsSequence = Array.isArray(vitals.limits) ? ++sessionLimitsSnapshotSequence : null;
  for (const id of sessionGoalUpdateIds(sid)) {
    const meta = sessionMetadataById.get(id) || {};
    const merged = mergeSessionVitals(vitals, meta.vitals);
    if (options.replay && meta.vitals?.activity) merged.activity = meta.vitals.activity;
    sessionMetadataById.set(id, {
      ...meta, vitals: merged,
      ...(limitsSequence !== null ? { vitalsLimitsSequence: limitsSequence } : {}),
    });
    if (sessionWindows.has(id)) {
      const win = sessionWindows.get(id);
      // Bootstrap sends the current activity snapshot after the replayed
      // window announcement. Only that snapshot can restore a live turn.
      // History routinely ends at Turn started even for completed work.
      if (win.awaitingBootstrapActivity && !options.replay && !processingLogReplay && vitals.activity) {
        win.awaitingBootstrapActivity = false;
        const state = vitals.activity.state;
        const phase = ['reasoning', 'awaiting-api', 'rate-limited'].includes(state) ? 'thinking'
          : ['tool-running', 'responding', 'stalled'].includes(state) ? 'running'
          : state === 'idle' ? 'idle' : '';
        if (phase && !win.ended && !win.phase.startsWith('waiting') && win.phase !== 'interrupting') {
          if (id === resolvePromptTargetSessionId()) setPhase(phase);
          else updateSessionWindow(id, { phase });
        }
      }
      renderSessionWindowVitals(win, merged);
      maybeRefreshSessionWindowActivityPill(id, win, merged);
    }
  }
  // Once per arrival (not per identity alias), from the incoming limits —
  // transitions are about what the wire just said, not the merged cache.
  maybeAlertLimitTransitions(sid, vitals.limits, options);
  // The header context meter can be riding this session's vitals.context
  // fallback (no live update_usage yet — bootstrap, restored sessions);
  // re-derive it so the recovered figure lands without waiting on usage.
  if (vitals.context && typeof renderForegroundSessionUsage === 'function') {
    renderForegroundSessionUsage();
  }
  refreshSessionVitalsTicker();
}

// Re-derive the status pill from wire activity when the DERIVED state
// (not its ticking elapsed text) changed — the pill claims "Thinking"
// only from live wire evidence, so it must follow activity updates and
// the time-driven stalled degradation, without re-rendering every tick.
function maybeRefreshSessionWindowActivityPill(sid, win, vitals) {
  if (!win || !win.phase || typeof applySessionWindowPhase !== 'function') return;
  const act = deriveSessionActivity(vitals?.activity);
  const key = act ? `${act.state}|${act.backgroundTasks.length}` : '';
  if (win.activityPillKey === key) return;
  win.activityPillKey = key;
  applySessionWindowPhase(win, sid, win.phase);
}

function applySessionVitalsFromReplayEntries(entries) {
  if (!Array.isArray(entries)) return;
  for (const entry of entries) {
    if (entry?.event !== 'session_vitals') continue;
    // Replayed history seeds the limit-transition tracker without
    // alerting — old status flips are not live news.
    applySessionVitals(entry, { replay: true });
  }
}

function sessionWindowMetaFromSession(session) {
  if (!session || typeof session !== 'object') return {};
  const meta = {
    name: session.name || session.display_name || session.thread_name,
    task: session.task,
    cwd: session.cwd || session.workdir || session.workDir,
    project_root: session.project_root,
    worktree: session.worktree,
    worktree_state: session.worktree_state,
    source: session.source,
    source_label: session.backend_source_label || session.source_label || prettyAgentName(session.backend_source || session.source || '') || session.backend_source || session.source,
    backend_source: session.backend_source,
    backend_session_id: session.backend_session_id,
    intendant_session_id: session.intendant_session_id,
    agent_command: session.agent_command || session.codex_command,
    claude_auth_mode: session.claude_auth_mode,
    codex_managed_context: session.codex_managed_context,
    codex_context_archive: session.codex_context_archive,
    capabilities: session.capabilities,
    parent_session_id: session.parent_session_id || session.parent_id,
    relationship_kind: session.relationship_kind || session.relationship,
    thread_source: session.thread_source,
    agent_nickname: session.agent_nickname,
    agenda: session.agenda,
    terminal: session.terminal,
    updated_at: session.updated_at,
    boot: session.boot && typeof session.boot === 'object'
      ? { ...session.boot, source_session_id: session.session_id }
      : session.boot,
  };
  if (
    Object.prototype.hasOwnProperty.call(session, 'goal') ||
    Object.prototype.hasOwnProperty.call(session, 'session_goal') ||
    Object.prototype.hasOwnProperty.call(session, 'sessionGoal')
  ) {
    meta.goal = session.goal ?? session.session_goal ?? session.sessionGoal;
  }
  return normalizeSessionWindowMeta(meta);
}

function applySessionRelationshipsFromSession(session) {
  if (!session || typeof session !== 'object') return;
  const relationships = [
    ...(Array.isArray(session.relationships) ? session.relationships : []),
    ...(Array.isArray(session.related_sessions) ? session.related_sessions : []),
  ];
  for (const rel of relationships) {
    if (!rel || typeof rel !== 'object') continue;
    applySessionRelationship(rel);
  }
}

function _foldSessionWindowMetadataRow(session, changedIds) {
  const meta = sessionWindowMetaFromSession(session);
  const ids = Array.from(new Set([
    session.session_id,
    session.resume_id,
    session.backend_session_id,
    session.intendant_session_id,
  ].map(id => String(id || '').trim()).filter(Boolean)));
  for (const id of ids) {
    sessionRowSeenIds.add(id);
    sessionRelationshipHydrationUnresolved.delete(id);
    const { meta: merged, changed } = mergeSessionWindowMetadata(id, meta);
    if (changed && sessionWindows.has(id)) updateSessionWindow(id, merged);
    if (changed) changedIds.add(id);
  }
  if (session.backend_session_id && session.session_id) {
    applySessionIdentity({
      session_id: session.session_id,
      backend_session_id: session.backend_session_id,
      source: session.backend_source,
      backend_source_label: session.backend_source_label,
    });
  }
  if (!sessionMetadataStatusIsTerminal(session)) {
    const rawSource = String(session.source || '').trim().toLowerCase();
    const source = rawSource === 'intendant'
      ? 'intendant'
      : normalizeAgentId(session.source || session.backend_source || '');
    const backendSessionId = String(session.backend_session_id || '').trim();
    const intendantSessionId = String(session.intendant_session_id || '').trim();
    const sessionId = String(session.session_id || '').trim();
    if (source && source !== 'intendant' && intendantSessionId) {
      clearStaleSessionWindowDetached(sessionId, 'session metadata reports an attached wrapper');
    }
    if (source === 'intendant' && backendSessionId) {
      clearStaleSessionWindowDetached(backendSessionId, 'wrapper metadata reports this session is attached');
    }
  }
  scheduleExternalSessionWindowTranscriptSyncFromMetadata(session);
}

// Full-corpus list applies fold thousands of rows; running that
// synchronously on every stream flush stalled the main thread. Small
// batches still fold inline (event-driven single-row refreshes stay
// immediate); large ones fold in idle-time slices. A batch arriving
// mid-fold queues behind it — latest wins, so every row is eventually
// folded with the newest data — and the DOM label refresh plus the
// persist run once per completed fold, not once per flush.
const SESSION_WINDOW_META_FOLD_SYNC_MAX = 400;
const SESSION_WINDOW_META_FOLD_CHUNK = 400;
let _sessionWindowMetaFold = null; // { rows, index, phase, changedIds, queued }

function cacheSessionWindowMetadata(sessions) {
  if (!Array.isArray(sessions)) return;
  if (sessions.length <= SESSION_WINDOW_META_FOLD_SYNC_MAX && !_sessionWindowMetaFold) {
    const changedIds = new Set();
    for (const session of sessions) {
      if (!session || typeof session !== 'object') continue;
      _foldSessionWindowMetadataRow(session, changedIds);
    }
    for (const session of sessions) {
      if (!session || typeof session !== 'object') continue;
      applySessionRelationshipsFromSession(session);
    }
    refreshSessionIdentityLabelsBulk(changedIds);
    persistSessionWindowState();
    return;
  }
  if (_sessionWindowMetaFold) {
    // Union-merge rather than replace: a small event-driven batch queued
    // behind an in-flight fold must not drop a queued full-corpus apply
    // (mergeSessionRows keeps newest-per-row).
    _sessionWindowMetaFold.queued = _sessionWindowMetaFold.queued
      ? mergeSessionRows(_sessionWindowMetaFold.queued, sessions)
      : sessions;
    return;
  }
  _sessionWindowMetaFold = { rows: sessions, index: 0, phase: 'meta', changedIds: new Set(), queued: null };
  _scheduleSessionWindowMetaFoldSlice();
}

function _scheduleSessionWindowMetaFoldSlice() {
  if (typeof requestIdleCallback === 'function') {
    requestIdleCallback(deadline => _runSessionWindowMetaFoldSlice(deadline), { timeout: 300 });
  } else {
    setTimeout(() => _runSessionWindowMetaFoldSlice(null), 16);
  }
}

function _runSessionWindowMetaFoldSlice(deadline) {
  const fold = _sessionWindowMetaFold;
  if (!fold) return;
  const hasBudget = () => deadline && typeof deadline.timeRemaining === 'function'
    ? deadline.timeRemaining() > 2
    : true;
  let processed = 0;
  while (processed < SESSION_WINDOW_META_FOLD_CHUNK && hasBudget()) {
    if (fold.index >= fold.rows.length) {
      if (fold.phase === 'meta') {
        fold.phase = 'relationships';
        fold.index = 0;
        continue;
      }
      _sessionWindowMetaFold = null;
      refreshSessionIdentityLabelsBulk(fold.changedIds);
      persistSessionWindowState();
      if (fold.queued) cacheSessionWindowMetadata(fold.queued);
      return;
    }
    const session = fold.rows[fold.index];
    fold.index += 1;
    if (!session || typeof session !== 'object') continue;
    if (fold.phase === 'meta') _foldSessionWindowMetadataRow(session, fold.changedIds);
    else applySessionRelationshipsFromSession(session);
    processed += 1;
  }
  _scheduleSessionWindowMetaFoldSlice();
}

// One DOM pass for a whole metadata batch. The per-id
// refreshSessionIdentityLabels (a document-wide querySelectorAll each)
// scanned the document once per changed id — a full-corpus list apply
// (~4.7k rows × ids) froze the tab for tens of seconds.
function refreshSessionIdentityLabelsBulk(changedIds) {
  if (!changedIds || changedIds.size === 0) return;
  const target = resolvePromptTargetSessionId();
  if (changedIds.has(target)) updateTaskTargetChip();
  document.querySelectorAll('.log-entry[data-session-id]').forEach(entry => {
    const sid = entry.dataset.sessionId;
    if (!changedIds.has(sid)) return;
    for (const child of entry.children) {
      if (child.classList?.contains('log-session')) {
        renderSessionIdentity(child, sid, { showName: false });
        applyPromptTargetLogSessionBadgeState(entry, target);
      }
    }
  });
}

function scheduleExternalSessionWindowTranscriptSyncFromMetadata(session) {
  if (!session || typeof session !== 'object' || sessionMetadataStatusIsTerminal(session)) return;
  const ids = new Set([
    session.session_id,
    session.resume_id,
    session.backend_session_id,
    session.backendSessionId,
    session.intendant_session_id,
    session.intendantSessionId,
  ].map(id => String(id || '').trim()).filter(Boolean));
  for (const id of ids) {
    const targetSid = sessionWindowTargetForLogSession(id) || id;
    if (!targetSid || !sessionWindows.has(targetSid)) continue;
    const win = sessionWindows.get(targetSid);
    const meta = sessionMetadataById.get(targetSid) || {};
    const source = externalSourceForSessionWindow(targetSid, win) ||
      normalizeAgentId(session.source || session.backend_source || session.backendSource || '');
    if (!source || source === 'intendant') continue;
    const status = String(session.status || meta.status || '').trim().toLowerCase();
    const goal = meta.goal || session.goal || session.session_goal || session.sessionGoal || null;
    const goalStatus = goal ? normalizeGoalStatus(goal.status || '') : '';
    const sessionComplete = status === 'complete' || status === 'completed';
    if (sessionComplete && goalStatus !== 'active') continue;
    if ((win?.ended || win?.phase === 'done') && goalStatus !== 'active') continue;
    scheduleExternalSessionWindowTranscriptSync(targetSid, 0);
  }
}

function sessionWindowMetadataRequestIds() {
  const ids = new Set();
  const add = value => {
    const id = String(value || '').trim();
    if (id) ids.add(id);
  };
  for (const [sid, win] of sessionWindows) {
    add(sid);
    const meta = sessionMetadataById.get(sid) || {};
    add(meta.backendSessionId);
    add(meta.intendantSessionId);
    for (const rel of sessionRelationships.values()) {
      if (rel.parentId === sid || rel.childId === sid) {
        // Negative-cached endpoints (no daemon row exists) stay out of the
        // periodic metadata poll — they made every 15s refresh a triple
        // store scan server-side.
        if (!sessionRelationshipHydrationUnresolved.has(rel.parentId)) add(rel.parentId);
        if (!sessionRelationshipHydrationUnresolved.has(rel.childId)) add(rel.childId);
      }
    }
    if (win?.source && sid) add(sid);
  }
  return Array.from(ids);
}

function sessionWindowMetadataUrl() {
  const ids = sessionWindowMetadataRequestIds();
  if (!ids.length) return '/api/sessions';
  return `/api/sessions?ids=${encodeURIComponent(ids.join(','))}`;
}

function readPersistedSessionWindowState() {
  try {
    const raw = localStorage.getItem(SESSION_WINDOW_STATE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed?.windows) ? parsed.windows : [];
  } catch (_) {
    return [];
  }
}

function sessionWindowPersistedSource(sessionId, win = null) {
  const sid = String(sessionId || '').trim();
  const meta = sid ? (sessionMetadataById.get(sid) || {}) : {};
  return normalizeAgentId(
    meta.backendSource ||
    meta.source ||
    meta.sourceLabel ||
    win?.source ||
    ''
  );
}

function persistedSessionWindowRecord(sessionId, win = null) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const meta = sessionMetadataById.get(sid) || {};
  const source = sessionWindowPersistedSource(sid, win);
  if (!source) return null;
  const record = { session_id: sid, source };
  if (meta.sourceLabel) record.source_label = meta.sourceLabel;
  if (meta.backendSource) record.backend_source = meta.backendSource;
  if (meta.backendSessionId) record.backend_session_id = meta.backendSessionId;
  if (meta.intendantSessionId) record.intendant_session_id = meta.intendantSessionId;
  if (meta.agentCommand) record.agent_command = meta.agentCommand;
  if (meta.claudeAuthMode) record.claude_auth_mode = meta.claudeAuthMode;
  if (meta.codexManagedContext) record.codex_managed_context = meta.codexManagedContext;
  if (meta.codexContextArchive) record.codex_context_archive = meta.codexContextArchive;
  if (meta.projectRoot) record.project_root = meta.projectRoot;
  if (meta.cwd) record.cwd = meta.cwd;
  if (meta.worktree) record.worktree = meta.worktree;
  if (meta.parentId && meta.relationshipKind) {
    record.parent_session_id = meta.parentId;
    record.relationship = meta.relationshipKind;
    record.ephemeral = !!meta.relationshipEphemeral;
  }
  return record;
}

// Trailing-debounced twin for the streaming path. updateSessionWindow runs
// per rendered log line (inferSessionPhaseFromLog flips phase on model/agent
// lines) and used to re-derive every window's record, JSON.stringify it, and
// synchronously localStorage.setItem — tens of disk-backed writes per second
// under load, forever. Metadata churn now coalesces into at most one write
// per second; structural transitions (open/close/layout ops) keep calling
// the immediate form, and pagehide/hidden flush a pending write so a closing
// tab still persists its newest state.
let sessionWindowPersistTimer = 0;
function schedulePersistSessionWindowState() {
  if (restoringPersistedSessionWindows || sessionWindowPersistTimer) return;
  sessionWindowPersistTimer = window.setTimeout(() => {
    sessionWindowPersistTimer = 0;
    persistSessionWindowState();
  }, 1000);
}

function flushPendingSessionWindowPersist() {
  if (!sessionWindowPersistTimer) return;
  clearTimeout(sessionWindowPersistTimer);
  sessionWindowPersistTimer = 0;
  persistSessionWindowState();
}
window.addEventListener('pagehide', flushPendingSessionWindowPersist);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) flushPendingSessionWindowPersist();
});

function persistSessionWindowState() {
  if (restoringPersistedSessionWindows) return;
  // A direct persist supersedes any scheduled one.
  if (sessionWindowPersistTimer) {
    clearTimeout(sessionWindowPersistTimer);
    sessionWindowPersistTimer = 0;
  }
  let windows = [];
  for (const [sid, win] of sessionWindows) {
    const record = persistedSessionWindowRecord(sid, win);
    if (record) windows.push(record);
  }
  // The cap drops records at PERSIST time, so the count of what was cut
  // rides the payload — restore has no other way to know it should tell
  // the user some windows will not come back.
  let dropped = 0;
  if (windows.length > SESSION_WINDOW_RESTORE_LIMIT) {
    const preferredIds = new Set([
      resolvePromptTargetSessionId(),
      currentSessionFullId,
      foregroundSessionFullId,
    ].filter(Boolean));
    const preferred = windows.filter(record => preferredIds.has(record.session_id));
    const rest = windows.filter(record => !preferredIds.has(record.session_id));
    dropped = windows.length - SESSION_WINDOW_RESTORE_LIMIT;
    windows = [...preferred, ...rest].slice(0, SESSION_WINDOW_RESTORE_LIMIT);
  }
  try {
    if (windows.length) {
      localStorage.setItem(
        SESSION_WINDOW_STATE_KEY,
        JSON.stringify(dropped > 0 ? { windows, dropped } : { windows })
      );
    } else {
      localStorage.removeItem(SESSION_WINDOW_STATE_KEY);
    }
  } catch (_) {}
}

function readPersistedSessionWindowDroppedCount() {
  try {
    const parsed = JSON.parse(localStorage.getItem(SESSION_WINDOW_STATE_KEY) || 'null');
    const n = Number(parsed?.dropped);
    return Number.isFinite(n) && n > 0 ? Math.floor(n) : 0;
  } catch (_) {
    return 0;
  }
}

function normalizePersistedSessionWindowRecord(record = {}) {
  const sessionId = String(record?.session_id || record?.sessionId || record?.id || '').trim();
  if (!sessionId) return null;
  const meta = normalizeSessionWindowMeta(record);
  const source = normalizeAgentId(record?.source || record?.backendSource || record?.backend_source || meta.backendSource || meta.source || '');
  if (!source) return null;
  meta.source = source;
  if (!meta.sourceLabel) meta.sourceLabel = prettyAgentName(source);
  return { sessionId, source, meta };
}

function restorePersistedSessionWindowsSoon(delay = 1200) {
  if (restoredPersistedSessionWindows) return;
  restoredPersistedSessionWindows = true;
  setTimeout(() => { restorePersistedSessionWindows(); }, delay);
}

async function restorePersistedSessionWindows() {
  const normalized = readPersistedSessionWindowState()
    .map(normalizePersistedSessionWindowRecord)
    .filter(Boolean);
  const records = normalized.slice(0, SESSION_WINDOW_RESTORE_LIMIT);
  const dropped = readPersistedSessionWindowDroppedCount() +
    Math.max(0, normalized.length - records.length);
  if (dropped > 0 && typeof showControlToast === 'function') {
    showControlToast(
      'info',
      `${dropped} session window${dropped === 1 ? '' : 's'} not restored — reopen them from Sessions`
    );
  }
  if (!records.length) return;
  restoringPersistedSessionWindows = true;
  try {
    for (const record of records) {
      sessionMetadataById.set(record.sessionId, {
        ...(sessionMetadataById.get(record.sessionId) || {}),
        ...record.meta,
      });
    }
    for (const record of records) {
      if (record.meta.parentId && record.meta.relationshipKind) {
        applySessionRelationship({
          parent_session_id: record.meta.parentId,
          child_session_id: record.sessionId,
          relationship: record.meta.relationshipKind,
          ephemeral: !!record.meta.relationshipEphemeral,
        });
      }
    }
    await Promise.all(records.map(record => restorePersistedSessionWindow(record)));
  } finally {
    restoringPersistedSessionWindows = false;
    persistSessionWindowState();
    stationScheduleUpdate();
  }
}

// ── Named session-window layouts ───────────────────────────────────────────
// Contract: window.intendantLayouts = { save, apply, list, remove } — the
// command palette binds these verbs; keep the shape exact. Snapshots reuse
// the persisted session-window record shape, and apply() restores through
// the same code path as page-load restore (replace semantics: windows not
// in the layout are hidden first; open windows in the layout keep their
// streamed history).
const SESSION_WINDOW_LAYOUT_KEY_PREFIX = 'intendant.ui2.layout.';

function sessionWindowLayoutKey(name) {
  const trimmed = String(name || '').trim();
  return trimmed ? SESSION_WINDOW_LAYOUT_KEY_PREFIX + trimmed : '';
}

function saveSessionWindowLayout(name) {
  const key = sessionWindowLayoutKey(name);
  if (!key) return null;
  const windows = [];
  for (const [sid, win] of sessionWindows) {
    const record = persistedSessionWindowRecord(sid, win);
    if (record) windows.push(record);
  }
  try {
    localStorage.setItem(key, JSON.stringify({ windows, saved_at: new Date().toISOString() }));
  } catch (_) {
    return null;
  }
  return windows.length;
}

function readSessionWindowLayout(name) {
  const key = sessionWindowLayoutKey(name);
  if (!key) return null;
  try {
    const parsed = JSON.parse(localStorage.getItem(key) || 'null');
    return Array.isArray(parsed?.windows) ? parsed : null;
  } catch (_) {
    return null;
  }
}

async function applySessionWindowLayout(name) {
  const layout = readSessionWindowLayout(name);
  if (!layout) return null;
  const records = layout.windows
    .map(normalizePersistedSessionWindowRecord)
    .filter(Boolean);
  const keep = new Set(records.map(record => record.sessionId));
  for (const sid of Array.from(sessionWindows.keys())) {
    if (!keep.has(sid)) removeSessionWindow(sid);
  }
  if (!records.length) return 0;
  restoringPersistedSessionWindows = true;
  try {
    for (const record of records) {
      sessionMetadataById.set(record.sessionId, {
        ...(sessionMetadataById.get(record.sessionId) || {}),
        ...record.meta,
      });
    }
    for (const record of records) {
      if (record.meta.parentId && record.meta.relationshipKind) {
        applySessionRelationship({
          parent_session_id: record.meta.parentId,
          child_session_id: record.sessionId,
          relationship: record.meta.relationshipKind,
          ephemeral: !!record.meta.relationshipEphemeral,
        });
      }
    }
    await Promise.all(records.map(record => restorePersistedSessionWindow(record)));
  } finally {
    restoringPersistedSessionWindows = false;
    persistSessionWindowState();
    stationScheduleUpdate();
  }
  return records.length;
}

function listSessionWindowLayouts() {
  const layouts = [];
  try {
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (!key || !key.startsWith(SESSION_WINDOW_LAYOUT_KEY_PREFIX)) continue;
      const name = key.slice(SESSION_WINDOW_LAYOUT_KEY_PREFIX.length);
      if (!name) continue;
      const layout = readSessionWindowLayout(name);
      layouts.push({
        name,
        windows: Array.isArray(layout?.windows) ? layout.windows.length : 0,
        saved_at: layout?.saved_at || '',
      });
    }
  } catch (_) {}
  layouts.sort((a, b) => a.name.localeCompare(b.name));
  return layouts;
}

function removeSessionWindowLayout(name) {
  const key = sessionWindowLayoutKey(name);
  if (!key) return false;
  try {
    if (localStorage.getItem(key) === null) return false;
    localStorage.removeItem(key);
    return true;
  } catch (_) {
    return false;
  }
}

window.intendantLayouts = {
  save: (name) => saveSessionWindowLayout(name),
  apply: (name) => applySessionWindowLayout(name),
  list: () => listSessionWindowLayouts(),
  remove: (name) => removeSessionWindowLayout(name),
};

function sessionWindowRecordFromReplayEntry(entry = {}, fallbackSessionId = '') {
  const event = String(entry.event || '').trim();
  const sessionId = String(entry.session_id || entry.sessionId || fallbackSessionId || '').trim();
  const base = {
    ...entry,
    session_id: sessionId,
    ts: entry.ts || entry.timestamp || '',
    ts_ms: entry.ts_ms ?? entry.tsMs,
    event_id: entry.event_id || entry.eventId || '',
    delivery: entry.delivery || entry.delivery_class || entry.deliveryClass || '',
    turn_id: entry.turn_id || entry.turnId || '',
    item_type: entry.item_type || entry.itemType || '',
    command_item_id: entry.command_item_id || entry.commandItemId || '',
    thread_item: entry.thread_item || entry.threadItem || null,
    thread_history_change: entry.thread_history_change || entry.threadHistoryChange || null,
    changed_items: entry.changed_items || entry.changedItems || [],
    changed_turns: entry.changed_turns || entry.changedTurns || [],
    removed_turn_ids: entry.removed_turn_ids || entry.removedTurnIds || [],
    command_execution: entry.command_execution || entry.commandExecution || null,
    user_turn_index: entry.user_turn_index ?? entry.userTurnIndex,
    user_turn_revision: entry.user_turn_revision ?? entry.userTurnRevision,
    replacement_for_user_turn_index: entry.replacement_for_user_turn_index ?? entry.replacementForUserTurnIndex,
    superseded: !!entry.superseded,
    superseded_reason: entry.superseded_reason || entry.supersededReason || '',
    full_output_available: !!(entry.full_output_available ?? entry.fullOutputAvailable),
    full_output_bytes: entry.full_output_bytes ?? entry.fullOutputBytes,
    full_output_lines: entry.full_output_lines ?? entry.fullOutputLines,
    text_truncated: !!(entry.text_truncated ?? entry.textTruncated),
    truncated_fields: entry.truncated_fields || entry.truncatedFields || [],
    output_session_id: entry.output_session_id || entry.outputSessionId || entry.session_id || entry.sessionId || fallbackSessionId,
    output_source: entry.output_source || entry.outputSource || entry.source || '',
  };
  let content = String(entry.content || entry.summary || entry.message || '').trim();
  let level = String(entry.level || '').trim();
  let source = String(entry.source || '').trim();
  let kind = entry.kind || '';

  if (event === 'replay_start' || event === 'context_snapshot') return null;
  if (event === 'log_entry' || !event) {
    if (!content) return null;
    return {
      ...base,
      level: level || 'info',
      source: source || 'system',
      content,
      kind,
      output_id: entry.output_id || entry.outputId || '',
      // User rows served by the daemon can carry renderable upload refs
      // (the UserMessageLog lane) — map them onto the same preview shape
      // the record builders render as a thumbnail strip.
      attachment_previews: userLogAttachmentPreviews(entry),
    };
  }
  if (event === 'session_note') {
    const noteText = String(entry.text || content || '').trim();
    if (!noteText) return null;
    return {
      ...base,
      level: 'info',
      source: source || 'note',
      content: noteText,
      kind: 'session_note',
      attachment_previews: sessionNoteAttachmentPreviews(entry),
    };
  }
  if (event === 'user_notification') {
    const command = userNotificationLogCommand(entry);
    if (!command) return null;
    return { ...base, ...command };
  }
  if (event === 'model_response') {
    if (!content) {
      const reasoning = String(entry.reasoning_summary || entry.reasoningSummary || '').trim();
      if (!reasoning) return null;
      // First-class thinking row (same grammar as the live WASM path and
      // the transcript-sync lanes: level model + kind reasoning, raw text)
      // so the dedupe signatures collapse this record with live copies.
      return { ...base, level: 'model', source: source || 'model', content: reasoning, kind: 'reasoning' };
    }
    level = 'model';
    return { ...base, level, source: source || 'model', content, kind };
  }
  if (event === 'agent_started') {
    content = String(entry.commands_preview || entry.commandsPreview || '').trim();
    if (!content) return null;
    // kind tool_call = command announcement (parity with the live WASM
    // path) — keeps replayed calls out of isCommandOutputLog's grouping.
    return { ...base, level: 'agent', source: source || 'agent', content, item_id: entry.item_id || entry.itemId || '', kind: kind || 'tool_call' };
  }
  if (event === 'agent_output') {
    const stdout = String(entry.stdout || '').trim();
    const stderr = String(entry.stderr || '').trim();
    content = stdout || stderr;
    if (!content) return null;
    return { ...base, level: stdout ? 'agent' : 'warn', source: source || 'agent', content, kind: kind || 'agent_output', output_id: entry.output_id || entry.outputId || '', item_id: entry.item_id || entry.itemId || '' };
  }
  if (event === 'presence_log') {
    if (!content) return null;
    return { ...base, level: level || 'info', source: 'presence', content, kind };
  }
  if (event === 'turn_started') {
    return { ...base, level: 'info', source: 'system', content: `Turn ${entry.turn || 0} started`, kind };
  }
  if (event === 'round_complete') {
    return { ...base, level: 'info', source: 'system', content: `Round ${entry.round || 0} complete (${entry.turns_in_round || entry.turnsInRound || 0} turns)`, kind };
  }
  if (event === 'done_signal') {
    content = content ? `Done signal: ${content}` : 'Done signal';
    return { ...base, level: 'detail', source: source || 'worker', content, kind };
  }
  if (event === 'task_complete') {
    // Live grammar (the WASM task_complete handler): reason, em-dash,
    // summary — so a replay-served completion reads (and derives phase)
    // like the live row did.
    const reason = String(entry.reason || '').trim() || 'done';
    const summary = String(entry.summary || '').trim();
    content = summary
      ? `Task complete: ${reason} — ${summary}`
      : `Task complete: ${reason}`;
    return { ...base, level: 'info', source: source || 'worker', content, kind };
  }
  if (event === 'session_started') {
    return { ...base, level: 'info', source: 'system', content: `Session started: ${sessionId}`, kind };
  }
  if (event === 'session_attached') {
    return { ...base, level: 'info', source: 'system', content: `Session attached: ${sessionId} (${source || entry.backend_source || ''})`, kind };
  }
  if (event === 'session_relationship') {
    const parent = String(entry.parent_session_id || entry.parentSessionId || '').trim();
    const child = String(entry.child_session_id || entry.childSessionId || '').trim();
    const relationship = String(entry.relationship || '').trim().toLowerCase() || 'relationship';
    const label = relationship === 'fork' ? 'Fork' : (relationship === 'side' ? 'Side thread' : (relationship === 'subagent' ? 'Subagent' : 'Session relationship'));
    return {
      ...base,
      session_id: child || parent || sessionId,
      level: 'info',
      source: 'session',
      content: `${label}: ${parent ? shortSessionId(parent) : 'unknown'} -> ${child ? shortSessionId(child) : 'unknown'}${entry.ephemeral ? ' (ephemeral)' : ''}`,
      kind,
    };
  }
  if (event === 'codex_thread_action_result') {
    const action = String(entry.action || '').trim().toLowerCase().replace(/_/g, '-') || 'action';
    const message = String(entry.message || '').trim();
    const success = entry.success !== false;
    return {
      ...base,
      level: success ? 'info' : 'error',
      source: 'codex',
      content: `/${action} ${success ? 'ok' : 'failed'}${sessionId ? ` for ${shortSessionId(sessionId)}` : ''}${message ? `: ${message}` : ''}`,
      kind,
    };
  }
  if (event === 'session_ended') {
    const reason = String(entry.reason || '').trim();
    return { ...base, level: 'info', source: 'system', content: `Session ended: ${sessionId}${reason ? ` - ${reason}` : ''}`, kind };
  }
  return null;
}

function renderRestoredSessionWindowEntries(win, entries, fallbackSessionId) {
  if (!win || !Array.isArray(entries)) return 0;
  const records = entries
    .map(entry => sessionWindowRecordFromReplayEntry(entry, fallbackSessionId))
    .filter(Boolean);
  if (!records.length) return 0;
  // The emptiness the caller checked can be stale by now: the fetch
  // awaited while the live replay/stream filled the window. Resetting
  // here wiped the streamed rows and re-rendered the fetched copy NEXT
  // TO their clones — merge into the streamed timeline instead.
  if (sessionWindowHasStreamedHistory(win)) {
    return appendMissingRestoredSessionWindowEntries(win, entries, fallbackSessionId);
  }
  resetSessionWindowLog(win);
  appendSessionWindowHistoryBatch(win, records, true);
  return records.length;
}

function updateSessionWindowRemotePageState(win, data = {}, source = '', sessionId = '') {
  if (!win || !data || data.error) return;
  const pageStart = Number(data.page_start ?? data.pageStart);
  const pageEnd = Number(data.page_end ?? data.pageEnd);
  const totalEntries = Number(data.total_entries ?? data.totalEntries);
  if (!Number.isFinite(pageStart) || pageStart < 0) return;
  win.remoteSource = normalizeAgentId(source || win.remoteSource || win.source || '');
  win.remoteSessionId = String(sessionId || win.remoteSessionId || win.sessionId || '').trim();
  win.remotePageStart = Number.isFinite(win.remotePageStart)
    ? Math.min(win.remotePageStart, pageStart)
    : pageStart;
  if (Number.isFinite(pageEnd) && pageEnd >= 0) {
    win.remotePageEnd = Number.isFinite(win.remotePageEnd)
      ? Math.max(win.remotePageEnd, pageEnd)
      : pageEnd;
  }
  if (Number.isFinite(totalEntries) && totalEntries >= 0) {
    win.remoteTotalEntries = totalEntries;
  }
  win.remoteHasOlder = win.remotePageStart > 0;
}

function sessionWindowTranscriptSignatureContent(value) {
  return compactSessionTextBounded(value, SESSION_TEXT_SIGNATURE_CHAR_LIMIT, { signature: true });
}

function sessionWindowTranscriptRenderedContentForRecord(record = {}) {
  const raw = String(record.content || record.summary || record.message || '');
  if (!raw) return '';
  if (raw.length > SESSION_RENDERED_SIGNATURE_CHAR_LIMIT || isSessionWindowCommandOutputRecord(record)) {
    return '';
  }
  try {
    const cnt = document.createElement('span');
    cnt.className = 'log-content';
    renderLogContentElement(cnt, record);
    return sessionWindowTranscriptContentForElement(cnt);
  } catch {
    return '';
  }
}

function sessionWindowTranscriptContentAliasesForRecord(record = {}) {
  const aliases = [];
  const seen = new Set();
  const add = (value) => {
    const content = sessionWindowTranscriptSignatureContent(value);
    if (!content || seen.has(content)) return;
    seen.add(content);
    aliases.push(content);
  };
  const raw = String(record.content || record.summary || record.message || '');
  add(raw);
  add(sessionWindowTranscriptRenderedContentForRecord(record));
  // A user row carrying the wrapper's supervision addendum also aliases
  // the prompt net of it, so the wrapper-lane row (always net) and a
  // backend-native transcript row (addendum-bearing when an older daemon
  // serves the raw rollout) pair as one delivery instead of rendering
  // twice. Turn metadata and the near-time bucket still have to agree —
  // this only removes the appended-boilerplate content skew.
  const markerAt = raw.indexOf(SESSION_SUPERVISION_ADDENDUM_MARKER);
  if (markerAt > 0) add(raw.slice(0, markerAt).trimEnd());
  return aliases;
}

function sessionWindowTranscriptSignatureParts(record = {}, fallbackSessionId = '') {
  const sessionId = String(record.session_id || record.sessionId || fallbackSessionId || '').trim();
  // The live WASM renderer labels system rows with ℹ. Session history
  // uses the wire source. They denote the same sender on an exact replay.
  const source = String(record.source || '').trim().toLowerCase();
  const contentAliases = sessionWindowTranscriptContentAliasesForRecord(record);
  const content = contentAliases[0] || '';
  const eventId = String(record.event_id || record.eventId || '').trim();
  const itemId = String(record.item_id || record.itemId || '').trim();
  const outputId = String(record.output_id || record.outputId || '').trim();
  const commandItemId = String(record.command_item_id || record.commandItemId || record.command_execution?.id || record.commandExecution?.id || '').trim();
  const turnId = String(record.turn_id || record.turnId || '').trim();
  const itemType = String(record.item_type || record.itemType || record.thread_item?.type || record.threadItem?.type || '').trim().toLowerCase();
  if (!sessionId || (!content && !eventId && !itemId && !outputId && !commandItemId)) return null;
  return {
    sessionId,
    ts: String(record.ts || record.timestamp || '').trim(),
    tsMs: record.ts_ms ?? record.tsMs,
    level: String(record.level || '').trim().toLowerCase(),
    source: source === 'ℹ' ? 'system' : source,
    kind: String(record.kind || '').trim().toLowerCase(),
    eventId,
    itemId,
    outputId,
    commandItemId,
    turnId,
    itemType,
    userTurnIndex: record.user_turn_index ?? record.userTurnIndex ?? '',
    userTurnRevision: record.user_turn_revision ?? record.userTurnRevision ?? '',
    replacementTurnIndex: record.replacement_for_user_turn_index ?? record.replacementForUserTurnIndex ?? '',
    content,
    contentAliases,
  };
}

function sessionWindowTranscriptSignaturesFromParts(parts, options = {}) {
  if (!parts) return [];
  const signatures = [];
  if (parts.eventId) signatures.push(['event', parts.sessionId, parts.eventId].join('\u001f'));
  if (parts.commandItemId) signatures.push(['command-item', parts.sessionId, parts.commandItemId].join('\u001f'));
  // kind joins the item identity: a tool CALL row and its OUTPUT rows now
  // share the tool_use id (output attribution), and an id-only signature
  // would dedupe one against the other.
  if (parts.itemId) signatures.push(['item', parts.sessionId, parts.kind, parts.itemId].join('\u001f'));
  if (parts.outputId) signatures.push(['output', parts.sessionId, parts.kind, parts.outputId].join('\u001f'));
  if (parts.turnId && parts.itemType && parts.itemId) {
    signatures.push(['thread-item', parts.sessionId, parts.turnId, parts.itemType, parts.itemId].join('\u001f'));
  }
  const hasUserTurn = String(parts.userTurnIndex || '').trim() !== '';
  const isUserMessage = parts.source === 'user' || parts.level === 'user';
  const canUseTextSignature = parts.level === 'model' ||
    parts.level === 'detail' ||
    parts.kind === 'agent_output' ||
    (isUserMessage && hasUserTurn);
  const contentAliases = Array.isArray(parts.contentAliases) && parts.contentAliases.length
    ? parts.contentAliases
    : [parts.content];
  for (const content of contentAliases) {
    const textParts = [
      parts.sessionId,
      parts.level,
      parts.source,
      parts.kind,
      parts.userTurnIndex,
      parts.userTurnRevision,
      parts.replacementTurnIndex,
      content,
    ];
    if (canUseTextSignature && (options.includeText !== false || !parts.ts)) {
      signatures.push(['text', ...textParts].join('\u001f'));
    }
    if (parts.ts) signatures.push(['exact', parts.ts, ...textParts].join('\u001f'));
    // Live round markers have only second precision. Their numbered
    // transcript counterparts also carry milliseconds.
    if (parts.source === 'system' && parts.level === 'info' && parts.ts &&
        /^Round \d+ complete \(\d+ turns\)$/.test(content)) {
      signatures.push(['round', parts.ts.replace(/\.\d{3}$/, ''), ...textParts].join('\u001f'));
    }
    if (parts.tsMs !== undefined && parts.tsMs !== null && parts.tsMs !== '') {
      signatures.push(['exact-ms', String(parts.tsMs), ...textParts].join('\u001f'));
    }
    if (isUserMessage && options.includeUserNearTime) {
      for (const timeBucket of sessionWindowTranscriptTimeBuckets(parts.ts)) {
        signatures.push([
          'user-near-time-text',
          parts.sessionId,
          parts.level,
          parts.source,
          parts.kind,
          parts.replacementTurnIndex,
          timeBucket,
          content,
        ].join('\u001f'));
      }
    }
  }
  return signatures;
}

function sessionWindowTranscriptSignaturesForRecord(record = {}, fallbackSessionId = '', options = {}) {
  return sessionWindowTranscriptSignaturesFromParts(
    sessionWindowTranscriptSignatureParts(record, fallbackSessionId),
    options
  );
}

function sessionWindowTranscriptContentForElement(element) {
  if (!element) return '';
  const clone = element.cloneNode(true);
  clone.querySelectorAll?.('.log-state-badges').forEach(el => el.remove());
  return clone.textContent || '';
}

function sessionWindowTranscriptContentForNode(node) {
  if (!node) return '';
  const contentEl = node.querySelector?.('.log-content');
  if (!contentEl) return node.textContent || '';
  return sessionWindowTranscriptContentForElement(contentEl);
}

function sessionWindowTranscriptSignaturesForNode(node, fallbackSessionId = '', options = {}) {
  if (!node) return [];
  const isCommandOutput = !!node.dataset?.outputId || node.dataset?.kind === 'agent_output';
  // Reasoning rows render a label + elided summary and defer their body,
  // so the raw text comes from the reasoning store (record-lane parity).
  const content = isCommandOutput
    ? (node.querySelector?.('.command-output-summary')?.textContent || '')
    : node.dataset?.kind === 'reasoning'
      ? reasoningLogNodeContent(node)
      : sessionWindowTranscriptContentForNode(node);
  const parts = sessionWindowTranscriptSignatureParts({
    session_id: node.dataset?.sessionId || fallbackSessionId,
    ts: node.querySelector?.('.log-ts')?.title || node.querySelector?.('.log-ts')?.textContent || '',
    ts_ms: node.dataset?.tsMs || '',
    level: node.dataset?.level || '',
    source: node.querySelector?.('.log-level')?.textContent || '',
    kind: node.dataset?.kind || '',
    event_id: node.dataset?.eventId || '',
    item_id: node.dataset?.itemId || '',
    output_id: node.dataset?.outputId || '',
    command_item_id: node.dataset?.commandItemId || '',
    turn_id: node.dataset?.turnId || '',
    item_type: node.dataset?.itemType || '',
    user_turn_index: node.dataset?.userTurnIndex,
    user_turn_revision: node.dataset?.userTurnRevision,
    replacement_for_user_turn_index: node.dataset?.replacementForUserTurnIndex,
    content,
  }, fallbackSessionId);
  return sessionWindowTranscriptSignaturesFromParts(parts, options);
}

// Per-item signature cache (log-append hot path). Computing a node item's
// signatures clones the node and walks it (sessionWindowTranscriptContentForElement),
// which made every streamed line O(retained history × cloneNode) through
// the full-history signature scans. Signatures are stable for an item's
// lifetime except for its session id, which retargets rewrite in place —
// so entries are keyed by the effective session id and recomputed when it
// changes. Both lanes cache per options variant ('near' =
// includeUserNearTime dedup passes): node-backed items honor options too,
// so a LIVE user node emits the near-time/turn signatures during
// hydration dedupe and pairs with its replayed copy (node signatures used
// to ignore options, which left live user rows invisible to the
// near-time bridge). Item content mutations (live command-output
// summaries) intentionally do not invalidate: their identity signatures
// (event/output/item ids) are immutable and their summary-text signatures
// never matched replayed records in the first place.
const _sessionWindowItemSignatureCache = new WeakMap();

function sessionWindowTranscriptSignaturesForHistoryItem(item, fallbackSessionId = '', options = {}) {
  if (!item || typeof item !== 'object') return [];
  const node = sessionWindowHistoryNode(item);
  const record = node ? null : sessionWindowHistoryRecord(item);
  if (!node && !record) return [];
  const ownSid = node
    ? String(node.dataset?.sessionId || '').trim()
    : String(record.session_id || record.sessionId || '').trim();
  const sid = ownSid || String(fallbackSessionId || '').trim();
  const optionsVariant = options.includeUserNearTime
    ? 'near'
    : (options.includeText === false ? 'noText' : 'def');
  const variant = (node ? 'node-' : 'record-') + optionsVariant;
  let cached = _sessionWindowItemSignatureCache.get(item);
  if (cached && cached.sid === sid && cached[variant]) return cached[variant];
  if (!cached || cached.sid !== sid) {
    cached = { sid };
    _sessionWindowItemSignatureCache.set(item, cached);
  }
  const signatures = node
    ? sessionWindowTranscriptSignaturesForNode(node, fallbackSessionId, options)
    : sessionWindowTranscriptSignaturesForRecord(record, fallbackSessionId, options);
  cached[variant] = signatures;
  return signatures;
}

function findSessionWindowHistoryIndexBySignatures(history, signatures, fallbackSessionId = '') {
  if (!Array.isArray(history) || !Array.isArray(signatures) || signatures.length === 0) return -1;
  const wanted = new Set(signatures);
  for (let i = 0; i < history.length; i++) {
    const itemSignatures = sessionWindowTranscriptSignaturesForHistoryItem(history[i], fallbackSessionId);
    if (itemSignatures.some(signature => wanted.has(signature))) return i;
  }
  return -1;
}

function sessionWindowTranscriptTimestampMs(value) {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  const raw = String(value || '').trim();
  if (!raw) return null;
  if (/^\d+$/.test(raw)) {
    const numeric = Number(raw);
    if (Number.isFinite(numeric) && numeric > 0) return numeric;
  }
  const parenthetical = raw.match(/\(([^()]+)\)\s*$/);
  if (parenthetical) {
    const parsed = Date.parse(parenthetical[1]);
    if (Number.isFinite(parsed)) return parsed;
  }
  const direct = Date.parse(raw);
  if (Number.isFinite(direct)) return direct;
  // Fractional seconds ride the session log's HH:MM:SS.mmm stamps — an
  // unmatched fraction made every replayed row timestamp-less, which
  // broke ordered merges (hydration landed as a tail block).
  let match = raw.match(/^(\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?$/);
  if (match) {
    const date = new Date();
    const fraction = match[4] ? Number(('0.' + match[4])) * 1000 : 0;
    date.setHours(Number(match[1]), Number(match[2]), Number(match[3] || 0), Math.round(fraction));
    return date.getTime();
  }
  match = raw.match(/^(\d{1,2})-(\d{1,2})\s+(\d{1,2}):(\d{2})(?::(\d{2}))?$/);
  if (match) {
    const date = new Date();
    date.setMonth(Number(match[1]) - 1, Number(match[2]));
    date.setHours(Number(match[3]), Number(match[4]), Number(match[5] || 0), 0);
    return date.getTime();
  }
  return null;
}

function sessionWindowTranscriptTimestampForHistoryItem(item) {
  const node = sessionWindowHistoryNode(item);
  if (node) {
    if (node.dataset?.tsMs) return sessionWindowTranscriptTimestampMs(node.dataset.tsMs);
    const ts = node.querySelector?.('.log-ts');
    return sessionWindowTranscriptTimestampMs(ts?.title || ts?.textContent || '');
  }
  const record = sessionWindowHistoryRecord(item);
  return sessionWindowTranscriptTimestampMs(record?.ts_ms ?? record?.tsMs ?? record?.ts ?? record?.timestamp ?? '');
}

// Near-time buckets for the turn-agnostic user-row bridge: the primary 5s
// floor lattice PLUS a half-offset (2.5s) lattice, so two copies of one
// prompt that straddle a primary floor boundary (observed live: live-lane
// dispatch ts vs transcript-lane backend ts, 2s apart across a boundary)
// still share the offset bucket — any pair within 2.5s provably shares at
// least one bucket. The lattices are namespaced ('a'/'b') so a primary
// bucket number never collides with an offset bucket number: matches stay
// within one lattice, which caps the pairable spread at <5s exactly like
// the single-bucket window did (deliberately NOT ±1-neighbor probing,
// which would let identical-text prompts up to ~15s apart collapse — the
// distinct-repeated-prompts safety bar).
function sessionWindowTranscriptTimeBuckets(value) {
  const ms = sessionWindowTranscriptTimestampMs(value);
  if (ms === null) return [];
  return ['a' + Math.floor(ms / 5000), 'b' + Math.floor((ms + 2500) / 5000)];
}

// Timestamp lookups for the insert-position scan cost a querySelector +
// parse per node item; an item's timestamp never changes once built, so
// cache it for the item's lifetime.
const _sessionWindowItemTimestampCache = new WeakMap();

function sessionWindowTranscriptTimestampForHistoryItemCached(item) {
  if (!item || typeof item !== 'object') return sessionWindowTranscriptTimestampForHistoryItem(item);
  if (_sessionWindowItemTimestampCache.has(item)) return _sessionWindowItemTimestampCache.get(item);
  const ts = sessionWindowTranscriptTimestampForHistoryItem(item);
  _sessionWindowItemTimestampCache.set(item, ts);
  return ts;
}

function insertSessionWindowHistoryRecords(win, records, shouldFollow) {
  if (!win || !Array.isArray(records) || records.length === 0) return;
  deduplicateSessionWindowHistory(win, shouldFollow);
  const history = ensureSessionWindowHistory(win);
  const wasRenderingTail = sessionWindowIsRenderingTail(win, history.length);
  const signatures = sessionWindowHistorySignatureSet(win, win.sessionId);
  let inserted = 0;
  // Monotonic scan boundary: every item before the previous insertion
  // point has a timestamp <= the previous record's (that is why the
  // previous scan passed it), so an ascending record can resume there —
  // placement is identical to the full scan. A descending record (or one
  // following a timestamp-less insert) restarts from 0.
  let scanFrom = 0;
  let lastInsertedTs = null;
  for (const record of records) {
    const item = retargetSessionWindowHistoryItem(
      prepareSessionWindowHistoryItem(record),
      win.sessionId
    );
    if (sessionWindowHistoryHasMatchingSignature(signatures, item, win.sessionId)) continue;
    stationTrackSessionWindowHistoryAnchor(item, win.sessionId);
    const recordTs = sessionWindowTranscriptTimestampMs(record.ts_ms ?? record.tsMs ?? record.ts ?? record.timestamp ?? '');
    let index = history.length;
    if (recordTs !== null) {
      const from = lastInsertedTs !== null && recordTs >= lastInsertedTs ? scanFrom : 0;
      for (let i = from; i < history.length; i++) {
        const itemTs = sessionWindowTranscriptTimestampForHistoryItemCached(history[i]);
        if (itemTs !== null && itemTs > recordTs) {
          index = i;
          break;
        }
      }
    }
    history.splice(index, 0, item);
    addSessionWindowHistorySignatures(signatures, item, win.sessionId);
    if (recordTs !== null) {
      scanFrom = index + 1;
      lastInsertedTs = recordTs;
    }
    inserted += 1;
  }
  if (inserted === 0) return;
  commitSessionWindowHistorySignatureAppend(win, signatures);
  deduplicateSessionWindowHistory(win, shouldFollow);
  if (shouldFollow || wasRenderingTail) {
    renderSessionWindowTail(win);
  } else {
    renderSessionWindowRange(win, win.renderStart);
  }
  applySessionWindowOutputScroll(win, shouldFollow);
  notifyMinimizedSessionWindowHistoryAppend(win);
}

function appendMissingRestoredSessionWindowEntries(win, entries, fallbackSessionId) {
  if (!win || !Array.isArray(entries)) return 0;
  const records = entries
    .map(entry => sessionWindowRecordFromReplayEntry(entry, fallbackSessionId))
    .filter(Boolean);
  if (!records.length) return 0;
  if (!sessionWindowHasStreamedHistory(win)) {
    resetSessionWindowLog(win);
    appendSessionWindowHistoryBatch(win, records, true);
    return records.length;
  }
  const removedDuplicates = deduplicateSessionWindowHistory(
    win,
    sessionWindowShouldFollowNextOutput(win)
  );
  const existing = new Set();
  for (const item of ensureSessionWindowHistory(win)) {
    for (const signature of sessionWindowTranscriptSignaturesForHistoryItem(item, fallbackSessionId, { includeUserNearTime: true })) {
      existing.add(signature);
    }
  }
  const missing = [];
  for (const record of records) {
    const signatures = sessionWindowTranscriptSignaturesForRecord(record, fallbackSessionId, { includeUserNearTime: true });
    if (signatures.length > 0 && signatures.some(signature => existing.has(signature))) continue;
    // The synthesized completed-terminal row (kind subagent_terminal,
    // served by the task-child hydration lane) and the live "Task
    // complete" LogEntry describe the same completion with different
    // timestamps and event ids, so signatures never pair them — content
    // is the identity here. A window that already shows a terminal row
    // must not gain a second one from a merge fetch.
    if (
      record.kind === 'subagent_terminal' &&
      sessionWindowHistoryHasTaskCompleteRow(win)
    ) continue;
    missing.push(record);
    for (const signature of signatures) {
      existing.add(signature);
    }
  }
  if (!missing.length) return removedDuplicates;
  insertSessionWindowHistoryRecords(win, missing, sessionWindowShouldFollowNextOutput(win));
  return missing.length + removedDuplicates;
}

// Does this window already render a "Task complete" line (live LogEntry
// or a previously merged terminal row)? Content-prefix identity — the
// only stable key both copies share (see the merge guard above).
function sessionWindowHistoryHasTaskCompleteRow(win) {
  return ensureSessionWindowHistory(win).some(item => {
    const node = sessionWindowHistoryNode(item);
    if (node) {
      const content = node.querySelector?.('.log-content');
      return String((content || node).textContent || '').startsWith('Task complete:');
    }
    const record = sessionWindowHistoryRecord(item);
    return String(record?.content || '').startsWith('Task complete:');
  });
}

function externalSessionWindowSyncRecord(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const targetSid = sessionWindowTargetForLogSession(sid) || sid;
  const win = sessionWindows.get(targetSid) || sessionWindows.get(sid) || null;
  if (!win) return null;
  const source = externalSourceForSessionWindow(targetSid, win) ||
    externalSourceForSessionWindow(sid, win);
  if (!source || source === 'intendant') return null;
  return { sessionId: targetSid, source, win };
}

function scheduleExternalSessionWindowTranscriptSync(sessionId, delay = 0) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const targetSid = sessionWindowTargetForLogSession(sid) || sid;
  if (!targetSid) return;
  if (externalSessionWindowSyncTimers.has(targetSid)) {
    clearTimeout(externalSessionWindowSyncTimers.get(targetSid));
  }
  const timeout = setTimeout(() => {
    externalSessionWindowSyncTimers.delete(targetSid);
    syncExternalSessionWindowTranscript(targetSid);
  }, Math.max(0, Number(delay) || 0));
  externalSessionWindowSyncTimers.set(targetSid, timeout);
}

async function syncExternalSessionWindowTranscript(sessionId) {
  const record = externalSessionWindowSyncRecord(sessionId);
  if (!record) return;
  const key = `${record.source}:${record.sessionId}`;
  if (externalSessionWindowSyncInFlight.has(key)) return;
  const now = Date.now();
  const lastAt = externalSessionWindowSyncLastAt.get(key) || 0;
  if (now - lastAt < EXTERNAL_SESSION_WINDOW_SYNC_COOLDOWN_MS) {
    scheduleExternalSessionWindowTranscriptSync(
      record.sessionId,
      EXTERNAL_SESSION_WINDOW_SYNC_COOLDOWN_MS - (now - lastAt)
    );
    return;
  }
  externalSessionWindowSyncInFlight.add(key);
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    let data = null;
    let lastError = null;
    const sources = record.source === 'intendant' ? [record.source] : [record.source, 'intendant'];
    for (const source of sources) {
      const candidate = await fetchSessionDetailPayload(record.sessionId, {
        source,
        limit: SESSION_WINDOW_RESTORE_LOG_LIMIT,
        signal: controller.signal,
        cache: 'no-store',
      });
      if (!candidate.error) {
        data = candidate;
        break;
      }
      lastError = new Error(candidate.error || 'session detail fetch failed');
      if (!sessionDetailErrorIsMissing(candidate)) break;
    }
    if (!data) throw lastError || new Error('session detail fetch failed');
    const entries = Array.isArray(data.entries) ? data.entries : [];
    applySessionIdentitiesFromReplayEntries(entries);
    applyExternalIdentitiesFromLogEntries(entries);
    applySessionGoalsFromReplayEntries(entries);
    applySessionPrsFromReplayEntries(entries);
    const targetSid = sessionWindowTargetForLogSession(record.sessionId) || record.sessionId;
    // Live-feed parity lane: fresh transcript-materialized reasoning rows
    // enter the MAIN Activity feed before the window merge below, so the
    // mirrored copy is already in the window history and the merge's
    // signature scan collapses the pair (41b-reasoning-log.js). Runs on
    // the empty fetch too — the first pass arms the per-session
    // watermark even when the transcript has no rows yet.
    const injected = injectTranscriptReasoningIntoLiveFeed(entries, targetSid, record.source);
    if (!entries.length) return;
    const targetWin = sessionWindows.get(targetSid) || record.win;
    updateSessionWindowRemotePageState(targetWin, data, record.source, record.sessionId);
    const rendered = appendMissingRestoredSessionWindowEntries(targetWin, entries, targetSid);
    if (rendered > 0 || injected > 0) stationScheduleUpdate();
  } catch (err) {
    console.warn('Failed to sync external session window transcript', record.sessionId, err);
  } finally {
    clearTimeout(timeout);
    externalSessionWindowSyncLastAt.set(key, Date.now());
    externalSessionWindowSyncInFlight.delete(key);
  }
}

function sessionWindowHasStreamedHistory(win) {
  return ensureSessionWindowHistory(win).some(item => {
    const node = sessionWindowHistoryNode(item);
    if (node) return !node.classList.contains('session-window-empty');
    const record = sessionWindowHistoryRecord(item);
    if (!record) return false;
    return String(record.content || '').trim() || record.kind === 'rollback_marker';
  });
}

// Hydration outcome flag (contract with the session-window placeholder
// renderer): win.hydrateError distinguishes "hydration failed" from
// "genuinely empty". Set on failure, cleared on any successful hydration
// pass; the signature reset forces updateSessionWindow past its
// no-metadata-change early return so renderers can react immediately.
function setSessionWindowHydrateError(win, err) {
  if (!win) return;
  const message = String(err?.message || err || 'hydration failed');
  if (win.hydrateError === message) return;
  win.hydrateError = message;
  win.metadataSignature = '';
  updateSessionWindow(win.sessionId, {});
}

function clearSessionWindowHydrateError(win) {
  if (!win || !win.hydrateError) return;
  win.hydrateError = '';
  win.metadataSignature = '';
  updateSessionWindow(win.sessionId, {});
}

async function hydrateRestoredSessionWindow(win, record) {
  const sid = String(record?.sessionId || win?.sessionId || '').trim();
  const source = normalizeAgentId(record?.source || win?.source || '');
  if (!sid || !source || !win || ensureSessionWindowHistory(win).length > 0) return;
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    let lastError = null;
    let data = null;
    const sources = source === 'intendant' ? [source] : [source, 'intendant'];
    for (const candidateSource of sources) {
      const candidate = await fetchSessionDetailPayload(sid, {
        source: candidateSource,
        limit: SESSION_WINDOW_RESTORE_LOG_LIMIT,
        signal: controller.signal,
        cache: 'no-store',
      });
      if (!candidate.error) {
        data = candidate;
        break;
      }
      lastError = new Error(candidate.error || 'session detail fetch failed');
      if (!sessionDetailErrorIsMissing(candidate)) break;
    }
    if (!data) throw lastError || new Error('session detail fetch failed');
    const entries = Array.isArray(data.entries) ? data.entries : [];
    applySessionIdentitiesFromReplayEntries(entries);
    applyExternalIdentitiesFromLogEntries(entries);
    applySessionGoalsFromReplayEntries(entries);
    applySessionPrsFromReplayEntries(entries);
    const targetSid = sessionWindowTargetForLogSession(sid) || sid;
    const targetWin = sessionWindows.get(targetSid) || (win.el?.isConnected ? win : null);
    updateSessionWindowRemotePageState(targetWin, data, source, sid);
    const rendered = renderRestoredSessionWindowEntries(targetWin, entries, targetSid);
    clearSessionWindowHydrateError(targetWin || win);
    fillRestoredSessionWindowTaskFromEntries(targetSid, entries);
    if (rendered > 0) {
      updateSessionWindow(targetSid, {
        phase: restoredSessionWindowPhaseFromEntries(entries, targetSid),
        ended: false,
      });
      stationScheduleUpdate();
    }
  } catch (err) {
    console.warn('Failed to hydrate restored session window', sid, err);
    setSessionWindowHydrateError(
      sessionWindows.get(sessionWindowTargetForLogSession(sid) || sid) || win,
      err
    );
  } finally {
    clearTimeout(timeout);
  }
}

// Hydration phase from the restored transcript's own evidence, mirroring
// inferSessionPhaseFromLog's terminal prefixes: the LAST phase-relevant
// row decides, so a completed Task child (whose hydration lane serves the
// synthesized terminal row) or an ended session rehydrates as done, while
// anything with activity after its last terminal — a resumed child —
// stays the historical blanket 'idle' and lets live events drive.
// Active states are deliberately NOT restored: a fetched transcript
// cannot prove a live turn or a live approval.
function restoredSessionWindowPhaseFromEntries(entries, fallbackSessionId) {
  if (!Array.isArray(entries)) return 'idle';
  for (let i = entries.length - 1; i >= 0; i--) {
    const record = sessionWindowRecordFromReplayEntry(entries[i], fallbackSessionId);
    if (!record) continue;
    const content = String(record.content || '');
    if (content.startsWith('Task complete:') || content.startsWith('Session ended:')) {
      return 'done';
    }
    if (content.startsWith('Agent interrupted:')) return 'interrupted';
    const level = String(record.level || '').toLowerCase();
    if (
      level === 'model' ||
      level === 'agent' ||
      content.startsWith('Turn ') ||
      content.startsWith('Running on display') ||
      content.startsWith('Approval required') ||
      content.startsWith('Question:') ||
      (content.startsWith('Round ') && content.includes(' complete'))
    ) {
      return 'idle';
    }
  }
  return 'idle';
}

// Restored windows can show "initial message pending" forever: the
// persisted record is identity/topology only (no task text), and a dead
// task child is absent from the session registry, so nothing ever fills
// the header. The hydrated transcript knows better — its first live user
// prompt IS the task — so once hydration succeeds, fill the metadata
// through the ordinary update path (normalize → merge → header render).
// Anything already present wins: live SessionStarted metadata, registry
// rows, and later fills all outrank this backstop, which only writes
// into a blank.
const SESSION_WINDOW_RESTORED_TASK_CHAR_LIMIT = 240;
function fillRestoredSessionWindowTaskFromEntries(sessionId, entries) {
  const sid = String(sessionId || '').trim();
  if (!sid || !Array.isArray(entries) || !entries.length) return;
  const meta = sessionMetadataById.get(sid) || {};
  if (compactSessionText(meta.task)) return;
  for (const entry of entries) {
    const record = sessionWindowRecordFromReplayEntry(entry, sid);
    if (!record || record.superseded) continue;
    const source = String(record.source || '').trim().toLowerCase();
    const level = String(record.level || '').trim().toLowerCase();
    if (source !== 'user' && level !== 'user') continue;
    const task = compactSessionTextBounded(
      record.content,
      SESSION_WINDOW_RESTORED_TASK_CHAR_LIMIT
    );
    if (!task) continue;
    updateSessionWindow(sid, { task });
    return;
  }
}

function sessionWindowHydrationRecord(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const win = sessionWindows.get(sid) || null;
  const meta = sessionMetadataById.get(sid) || {};
  let source = normalizeAgentId(
    meta.backendSource ||
    meta.backend_source ||
    meta.source ||
    meta.sourceLabel ||
    win?.source ||
    ''
  );
  const backendSessionId = String(meta.backendSessionId || meta.backend_session_id || '').trim();
  if (backendSessionId && backendSessionId !== sid) source = 'intendant';
  if (!source) return null;
  return { sessionId: sid, source, meta };
}

async function hydrateSessionWindowIfEmpty(sessionId) {
  const sid = String(sessionId || '').trim();
  const win = sid ? sessionWindows.get(sid) : null;
  if (!sid || !win || ensureSessionWindowHistory(win).length > 0) return;
  if (sessionWindowRestoreIsInFlightFor(sid)) return;
  sessionWindowRestoreInFlight.add(sid);
  try {
    let record = sessionWindowHydrationRecord(sid);
    if (!record) {
      // daemonApi (transport F2): tunnel first, direct HTTP per the
      // GET-twin fallback policy (cache posture preserved).
      const resp = await daemonApi.request('api_sessions', { ids: [sid] }, { cache: 'no-store' });
      if (resp.ok) {
        cacheSessionWindowMetadata(resp.body);
      }
      record = sessionWindowHydrationRecord(sid);
    }
    // No hydration record is NOT an error: internal sessions (source
    // 'intendant' normalizes to '') are filled by the live stream, never
    // by this path — only real fetch failures set the flag.
    if (record) await hydrateRestoredSessionWindow(win, record);
  } catch (err) {
    console.warn('Failed to hydrate session window', sid, err);
    setSessionWindowHydrateError(sessionWindows.get(sid) || win, err);
  } finally {
    sessionWindowRestoreInFlight.delete(sid);
  }
}

async function restorePersistedSessionWindow(record) {
  const sid = String(record?.sessionId || '').trim();
  const source = normalizeAgentId(record?.source || '');
  if (!sid || !source || sessionWindowRestoreIsInFlightFor(sid)) return;
  const existing = sessionWindows.get(sid);
  if (existing && ensureSessionWindowHistory(existing).length > 0) return;
  sessionWindowRestoreInFlight.add(sid);
  try {
    const win = ensureSessionWindow(sid, {
      ...(record.meta || {}),
      source,
      source_label: prettyAgentName(source),
      phase: 'idle',
      ended: false,
    });
    if (!win) return;
    setSessionWindowDetached(sid, true, 'restored from browser state');
    updateSessionWindow(sid, {
      source,
      source_label: prettyAgentName(source),
      phase: 'idle',
      ended: false,
    });
    stationScheduleUpdate();
    await hydrateRestoredSessionWindow(win, record);
  } catch (err) {
    console.warn('Failed to restore session window', sid, err);
  } finally {
    sessionWindowRestoreInFlight.delete(sid);
  }
}

// Forever-failing polls must not be silent, but they must stay quiet
// (no toast spam): warn once per cause on the console and flag the
// affected windows (win.metaStale) so placeholder logic can distinguish
// "no data yet" from "polling is failing". Recovery clears the flags and
// re-arms the warn for the next failure streak.
const _sessionPollFailureWarned = new Set();

function noteSessionMetadataPollFailure(cause, err, sessionIds = null) {
  if (!_sessionPollFailureWarned.has(cause)) {
    _sessionPollFailureWarned.add(cause);
    console.warn(`[dashboard] ${cause} failing; retrying quietly (warned once per streak)`, err);
  }
  const ids = Array.isArray(sessionIds) ? sessionIds : Array.from(sessionWindows.keys());
  for (const id of ids) {
    const win = sessionWindows.get(String(id || '').trim());
    if (win) win.metaStale = true;
  }
}

function noteSessionMetadataPollRecovery(cause, sessionIds = null) {
  _sessionPollFailureWarned.delete(cause);
  const ids = Array.isArray(sessionIds) ? sessionIds : Array.from(sessionWindows.keys());
  for (const id of ids) {
    const win = sessionWindows.get(String(id || '').trim());
    if (win && win.metaStale) win.metaStale = false;
  }
}

function shouldPollSessionWindowMetadata() {
  return sessionWindows.size > 0 && activeTab === 'activity' && !document.hidden;
}

function refreshSessionWindowMetadata(delay = 0, options = {}) {
  const run = () => {
    if (!options.force && !shouldPollSessionWindowMetadata()) return null;
    if (sessionMetadataRefreshInFlight) return sessionMetadataRefreshInFlight;
    const ids = sessionWindowMetadataRequestIds();
    const url = sessionWindowMetadataUrl();
    const loadMetadata = async () => {
      // daemonApi (transport F2): tunnel first, direct HTTP per the
      // GET-twin fallback policy (`url` survives as the error label).
      const resp = await daemonApi.request('api_sessions', ids.length ? { ids } : { limit: 'all' });
      if (!resp.ok) throw new Error(`${url} returned ${resp.status}`);
      return resp.body;
    };
    sessionMetadataRefreshInFlight = loadMetadata()
      .then(sessions => {
        cacheSessionWindowMetadata(sessions);
        noteSessionMetadataPollRecovery('session metadata poll');
      })
      .catch(err => noteSessionMetadataPollFailure('session metadata poll', err))
      .finally(() => {
        sessionMetadataRefreshInFlight = null;
      });
    return sessionMetadataRefreshInFlight;
  };
  if (delay > 0) setTimeout(run, delay);
  else run();
}

function syncSessionWindowMetadataRefresh() {
  if (shouldPollSessionWindowMetadata()) {
    if (!sessionMetadataRefreshTimer) {
      refreshSessionWindowMetadata();
      sessionMetadataRefreshTimer = setInterval(() => {
        if (!shouldPollSessionWindowMetadata()) {
          syncSessionWindowMetadataRefresh();
          return;
        }
        refreshSessionWindowMetadata();
      }, SESSION_METADATA_REFRESH_MS);
    }
    return;
  }
  if (sessionMetadataRefreshTimer) {
    clearInterval(sessionMetadataRefreshTimer);
    sessionMetadataRefreshTimer = null;
  }
}

document.addEventListener('visibilitychange', syncSessionWindowMetadataRefresh);

function readStoredSessionWindowGridHeight() {
  try {
    const raw = localStorage.getItem(SESSION_WINDOW_GRID_HEIGHT_KEY);
    const n = Number(raw);
    return Number.isFinite(n) && n > 0 ? n : null;
  } catch {
    return null;
  }
}

function storeSessionWindowGridHeight(heightPx) {
  try {
    if (heightPx) localStorage.setItem(SESSION_WINDOW_GRID_HEIGHT_KEY, String(Math.round(heightPx)));
    else localStorage.removeItem(SESSION_WINDOW_GRID_HEIGHT_KEY);
  } catch {}
}

function readStoredConcurrentLogMode() {
  try {
    const mode = localStorage.getItem(CONCURRENT_LOG_MODE_KEY);
    return [CONCURRENT_LOG_MODE_NORMAL, CONCURRENT_LOG_MODE_MINIMIZED, CONCURRENT_LOG_MODE_MAXIMIZED].includes(mode)
      ? mode
      : CONCURRENT_LOG_MODE_NORMAL;
  } catch {
    return CONCURRENT_LOG_MODE_NORMAL;
  }
}

function storeConcurrentLogMode(mode) {
  try {
    if (mode === CONCURRENT_LOG_MODE_NORMAL) localStorage.removeItem(CONCURRENT_LOG_MODE_KEY);
    else localStorage.setItem(CONCURRENT_LOG_MODE_KEY, mode);
  } catch {}
}

function mainLogContainers() {
  const containers = [];
  if (concurrentLogDetachedFragment) containers.push(concurrentLogDetachedFragment);
  const stream = document.getElementById('log-stream');
  if (stream) containers.push(stream);
  return containers;
}

function currentMainLogContainer() {
  return concurrentLogDetachedFragment || document.getElementById('log-stream');
}

function clearMainLogContainers() {
  const stream = document.getElementById('log-stream');
  if (stream) stream.replaceChildren();
  if (concurrentLogDetachedFragment) concurrentLogDetachedFragment.replaceChildren();
}

function pruneMainLogContainer(container = currentMainLogContainer()) {
  if (!container) return;
  const removeExcess = () => {
    while (logEntryCount > 10000) {
      const first = container.querySelector('.log-entry, .log-turn-sep');
      if (!first) break;
      // A pruned command-output group must leave the strong registry too:
      // commandOutputGroups otherwise pins the detached entry DOM, its
      // clone views, and the full accumulated copy text for the lifetime
      // of the page (clearLogs was the only eviction). Live clones keep
      // the group reachable through their own click closures.
      const groupId = first.dataset ? first.dataset.outputGroupId : '';
      if (groupId) commandOutputGroups.delete(groupId);
      first.remove();
      logEntryCount--;
    }
  };
  // When the user is scrolled up in the live stream, pruning from the top
  // must not drag their view — compensate scrollTop for the removed height.
  const scroller = container.nodeType === 1 && container.id === 'log-stream' && !autoScroll
    ? container
    : null;
  if (scroller) {
    adjustScrollForRemovedAbove(scroller, removeExcess);
  } else {
    removeExcess();
  }
}

function shouldDetachConcurrentLogStream() {
  // ui-v2 Focus layout: the combined stream IS the visible surface (the
  // grid is CSS-hidden without touching its .hidden class) — never park
  // the stream in the detached fragment there, or Focus shows nothing.
  const root = document.documentElement;
  if (root.dataset.ui2Layout !== 'grid') return false;
  const grid = document.getElementById('session-window-grid');
  return !!grid
    && !grid.classList.contains('hidden')
    && concurrentLogMode === CONCURRENT_LOG_MODE_MINIMIZED;
}

function detachConcurrentLogStream() {
  const stream = document.getElementById('log-stream');
  if (!stream || concurrentLogDetachedFragment) return;
  concurrentLogDetachedScrollTop = stream.scrollTop || 0;
  const fragment = document.createDocumentFragment();
  while (stream.firstChild) fragment.appendChild(stream.firstChild);
  concurrentLogDetachedFragment = fragment;
}

function attachConcurrentLogStream() {
  const stream = document.getElementById('log-stream');
  if (!stream || !concurrentLogDetachedFragment) return;
  const fragment = concurrentLogDetachedFragment;
  concurrentLogDetachedFragment = null;
  stream.appendChild(fragment);
  applyHostFilter();
  updatePromptTargetLogSessionBadges();
  if (autoScroll) {
    stream.scrollTop = stream.scrollHeight;
  } else {
    stream.scrollTop = Math.min(concurrentLogDetachedScrollTop, stream.scrollHeight);
  }
}

function syncConcurrentLogStreamMount() {
  if (shouldDetachConcurrentLogStream()) detachConcurrentLogStream();
  else attachConcurrentLogStream();
}

function sessionWindowGridAvailableHeight() {
  const pane = document.getElementById('activity-log-pane');
  const grid = document.getElementById('session-window-grid');
  const paneHeight = pane?.clientHeight || window.innerHeight || 600;
  if (!pane || !grid) return paneHeight;
  const paneRect = pane.getBoundingClientRect();
  const gridRect = grid.getBoundingClientRect();
  const gridTop = gridRect.height > 0 ? gridRect.top : paneRect.top;
  const topOffset = Math.max(0, gridTop - paneRect.top);
  return Math.max(
    SESSION_WINDOW_GRID_MIN_HEIGHT + CONCURRENT_LOG_MIN_HEIGHT,
    paneRect.height - topOffset
  );
}

function maxSessionWindowGridHeight() {
  const availableHeight = sessionWindowGridAvailableHeight();
  return Math.max(
    SESSION_WINDOW_GRID_MIN_HEIGHT,
    Math.min(
      Math.round(availableHeight * SESSION_WINDOW_GRID_MAX_RATIO),
      availableHeight - CONCURRENT_LOG_MIN_HEIGHT
    )
  );
}

function clampSessionWindowGridHeight(heightPx) {
  const n = Number(heightPx);
  if (!Number.isFinite(n)) return null;
  return Math.round(Math.max(
    SESSION_WINDOW_GRID_MIN_HEIGHT,
    Math.min(n, maxSessionWindowGridHeight())
  ));
}

function defaultSessionWindowGridHeight() {
  const availableHeight = sessionWindowGridAvailableHeight();
  return clampSessionWindowGridHeight(Math.round(availableHeight * SESSION_WINDOW_GRID_DEFAULT_RATIO));
}

function measureSessionWindowGridNaturalHeight() {
  const grid = document.getElementById('session-window-grid');
  if (!grid || grid.classList.contains('hidden')) return null;
  const previousHeight = grid.style.height;
  const previousMaxHeight = grid.style.maxHeight;
  const wasResized = grid.classList.contains('resized');

  grid.classList.remove('resized');
  grid.style.height = 'auto';
  grid.style.maxHeight = 'none';
  const naturalHeight = grid.scrollHeight;

  grid.style.height = previousHeight;
  grid.style.maxHeight = previousMaxHeight;
  grid.classList.toggle('resized', wasResized);

  return Number.isFinite(naturalHeight) && naturalHeight > 0 ? naturalHeight : null;
}

function fitSessionWindowGridHeight() {
  const naturalHeight = measureSessionWindowGridNaturalHeight();
  const maxHeight = maxSessionWindowGridHeight();
  const height = naturalHeight === null
    ? defaultSessionWindowGridHeight()
    : Math.min(Math.round(naturalHeight), maxHeight);
  return Math.round(Math.max(
    SESSION_WINDOW_GRID_FIT_MIN_HEIGHT,
    Math.min(height, maxHeight)
  ));
}

function syncSessionWindowGridControls() {
  const grid = document.getElementById('session-window-grid');
  const handle = document.getElementById('session-window-grid-resize-handle');
  const logLabel = document.getElementById('concurrent-log-label');
  if (!grid || !handle) return;
  const showGrid = !grid.classList.contains('hidden');
  syncConcurrentLogModeUi();
  const showResize =
    showGrid
    && !grid.classList.contains('maximized')
    && concurrentLogMode === CONCURRENT_LOG_MODE_NORMAL;
  if (logLabel) logLabel.classList.toggle('hidden', !showGrid);
  handle.classList.toggle('hidden', !showResize);
}

function syncConcurrentLogModeUi() {
  const pane = document.getElementById('activity-log-pane');
  const grid = document.getElementById('session-window-grid');
  const label = document.getElementById('concurrent-log-label');
  const resize = document.getElementById('concurrent-log-resize');
  const minimize = document.getElementById('concurrent-log-minimize');
  const maximize = document.getElementById('concurrent-log-maximize');
  const showGrid = !!grid && !grid.classList.contains('hidden');
  if (!pane) return;
  const mode = showGrid ? concurrentLogMode : CONCURRENT_LOG_MODE_NORMAL;
  pane.classList.toggle('concurrent-log-minimized', mode === CONCURRENT_LOG_MODE_MINIMIZED);
  pane.classList.toggle('concurrent-log-maximized', mode === CONCURRENT_LOG_MODE_MAXIMIZED);
  if (label) label.classList.toggle('hidden', !showGrid);
  if (resize) {
    const fitted = showGrid && concurrentLogFitToSessionWindows && mode === CONCURRENT_LOG_MODE_NORMAL;
    resize.title = fitted
      ? 'Restore previous concurrent view size'
      : 'Resize concurrent view around session windows';
    resize.setAttribute('aria-label', resize.title);
    resize.setAttribute('aria-pressed', fitted ? 'true' : 'false');
  }
  if (minimize) {
    const minimized = mode === CONCURRENT_LOG_MODE_MINIMIZED;
    minimize.textContent = minimized ? '+' : '-';
    minimize.title = minimized ? 'Restore concurrent view' : 'Minimize concurrent view';
    minimize.setAttribute('aria-label', minimize.title);
    minimize.setAttribute('aria-pressed', minimized ? 'true' : 'false');
  }
  if (maximize) {
    const maximized = mode === CONCURRENT_LOG_MODE_MAXIMIZED;
    maximize.innerHTML = maximized ? '&#x2750;' : '&#x26F6;';
    maximize.title = maximized ? 'Restore concurrent view' : 'Maximize concurrent view';
    maximize.setAttribute('aria-label', maximize.title);
    maximize.setAttribute('aria-pressed', maximized ? 'true' : 'false');
  }
  syncConcurrentLogStreamMount();
}

function setConcurrentLogMode(mode) {
  const next = [CONCURRENT_LOG_MODE_MINIMIZED, CONCURRENT_LOG_MODE_MAXIMIZED].includes(mode)
    ? mode
    : CONCURRENT_LOG_MODE_NORMAL;
  concurrentLogMode = next;
  storeConcurrentLogMode(next);
  if (next === CONCURRENT_LOG_MODE_NORMAL) {
    applySessionWindowGridHeight();
  } else {
    syncSessionWindowGridControls();
  }
}

function setConcurrentLogFitToSessionWindows(fitted) {
  concurrentLogFitToSessionWindows = !!fitted;
  if (concurrentLogFitToSessionWindows) {
    concurrentLogMode = CONCURRENT_LOG_MODE_NORMAL;
    storeConcurrentLogMode(concurrentLogMode);
  }
  applySessionWindowGridHeight();
}

function toggleConcurrentLogFitToSessionWindows() {
  const active = concurrentLogFitToSessionWindows && concurrentLogMode === CONCURRENT_LOG_MODE_NORMAL;
  setConcurrentLogFitToSessionWindows(!active);
}

function scheduleSessionWindowGridFit() {
  if (!concurrentLogFitToSessionWindows || concurrentLogMode !== CONCURRENT_LOG_MODE_NORMAL) return;
  if (sessionWindowGridFitRenderHandle) return;
  sessionWindowGridFitRenderHandle = requestAnimationFrame(() => {
    sessionWindowGridFitRenderHandle = 0;
    applySessionWindowGridHeight();
  });
}

function applySessionWindowGridHeight() {
  const grid = document.getElementById('session-window-grid');
  if (!grid) return;
  const hasCustomHeight = sessionWindowGridHeightPx !== null;
  const useFitHeight = concurrentLogFitToSessionWindows
    && concurrentLogMode === CONCURRENT_LOG_MODE_NORMAL;
  const height = useFitHeight
    ? fitSessionWindowGridHeight()
    : (hasCustomHeight
      ? clampSessionWindowGridHeight(sessionWindowGridHeightPx)
      : defaultSessionWindowGridHeight());
  if (!useFitHeight && hasCustomHeight) sessionWindowGridHeightPx = height;
  if (height) {
    grid.style.setProperty('--session-window-grid-height', `${height}px`);
    grid.classList.add('resized');
  } else {
    grid.style.removeProperty('--session-window-grid-height');
    grid.classList.remove('resized');
  }
  syncSessionWindowGridControls();
  scheduleSessionRelationshipRender();
}

function setSessionWindowGridHeight(heightPx, persist = true) {
  concurrentLogFitToSessionWindows = false;
  sessionWindowGridHeightPx = clampSessionWindowGridHeight(heightPx);
  if (persist) storeSessionWindowGridHeight(sessionWindowGridHeightPx);
  applySessionWindowGridHeight();
}

function resetSessionWindowGridHeight() {
  concurrentLogFitToSessionWindows = true;
  sessionWindowGridHeightPx = null;
  storeSessionWindowGridHeight(null);
  applySessionWindowGridHeight();
}

function startSessionWindowGridResize(ev) {
  const grid = document.getElementById('session-window-grid');
  const handle = document.getElementById('session-window-grid-resize-handle');
  if (!grid || !handle || grid.classList.contains('hidden') || grid.classList.contains('maximized')) return;
  ev.preventDefault();
  sessionWindowGridResizeDrag = {
    pointerId: ev.pointerId,
    startY: ev.clientY,
    startHeight: grid.getBoundingClientRect().height,
  };
  handle.classList.add('dragging');
  handle.setPointerCapture?.(ev.pointerId);
}

function updateSessionWindowGridResize(ev) {
  if (!sessionWindowGridResizeDrag || ev.pointerId !== sessionWindowGridResizeDrag.pointerId) return;
  ev.preventDefault();
  const nextHeight = sessionWindowGridResizeDrag.startHeight + (ev.clientY - sessionWindowGridResizeDrag.startY);
  setSessionWindowGridHeight(nextHeight, false);
}

function endSessionWindowGridResize(ev) {
  if (!sessionWindowGridResizeDrag || ev.pointerId !== sessionWindowGridResizeDrag.pointerId) return;
  const handle = document.getElementById('session-window-grid-resize-handle');
  handle?.classList.remove('dragging');
  handle?.releasePointerCapture?.(ev.pointerId);
  storeSessionWindowGridHeight(sessionWindowGridHeightPx);
  sessionWindowGridResizeDrag = null;
}

function copyTextToClipboard(text) {
  const value = String(text || '');
  if (!value) return Promise.reject(new Error('Nothing to copy'));
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    return navigator.clipboard.writeText(value);
  }
  return new Promise((resolve, reject) => {
    const ta = document.createElement('textarea');
    ta.value = value;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.left = '-9999px';
    ta.style.top = '0';
    document.body.appendChild(ta);
    ta.select();
    try {
      if (document.execCommand('copy')) resolve();
      else reject(new Error('Copy command failed'));
    } catch (err) {
      reject(err);
    } finally {
      ta.remove();
    }
  });
}

function setLogEntryCopyText(entry, textOrRef) {
  if (!entry) return null;
  const ref = textOrRef && typeof textOrRef === 'object' && Object.prototype.hasOwnProperty.call(textOrRef, 'text')
    ? textOrRef
    : { text: String(textOrRef ?? '') };
  logEntryCopyTextByEntry.set(entry, ref);
  return ref;
}

function copyLogEntryCopyText(sourceEntry, targetEntry) {
  const ref = sourceEntry ? logEntryCopyTextByEntry.get(sourceEntry) : null;
  if (ref && targetEntry) logEntryCopyTextByEntry.set(targetEntry, ref);
}

function getLogEntryCopyText(entry) {
  const ref = entry ? logEntryCopyTextByEntry.get(entry) : null;
  if (ref) return String(ref.text ?? '');
  return entry?.querySelector?.('.log-content')?.innerText || '';
}

// Async twin for capped copy refs: a command-output group whose streamed
// text outgrew COMMAND_OUTPUT_COPY_TEXT_CAP carries a fetchText resolver
// (the persisted-output lane) instead of retaining megabytes in the ref.
// Falls back to the captured prefix if the fetch fails.
async function resolveLogEntryCopyText(entry) {
  const ref = entry ? logEntryCopyTextByEntry.get(entry) : null;
  if (ref && typeof ref.fetchText === 'function') {
    try {
      const text = await ref.fetchText();
      if (text) return String(text);
    } catch (err) {
      console.warn('lazy copy-text fetch failed; copying captured prefix', err);
    }
  }
  return getLogEntryCopyText(entry);
}

function resetLogCopyButton(btn) {
  if (!btn) return;
  btn.classList.remove('copied');
  btn.innerHTML = '&#x29C9;';
  btn.title = 'Copy raw log entry';
  btn.setAttribute('aria-label', btn.title);
}

async function onLogCopyButtonClick(ev) {
  ev.preventDefault();
  ev.stopPropagation();
  const btn = ev.currentTarget;
  const entry = btn.closest('.log-entry');
  try {
    await copyTextToClipboard(await resolveLogEntryCopyText(entry));
    btn.classList.add('copied');
    btn.innerHTML = '&#x2713;';
    btn.title = 'Copied';
    btn.setAttribute('aria-label', btn.title);
    clearTimeout(btn._copyResetTimer);
    btn._copyResetTimer = setTimeout(() => resetLogCopyButton(btn), 1200);
  } catch (e) {
    showControlToast('error', 'Copy failed: ' + (e?.message || e));
  }
}

function wireLogCopyButton(entry) {
  const btn = entry?.querySelector?.(':scope > .log-copy-entry');
  if (!btn || wiredLogCopyButtons.has(btn)) return;
  wiredLogCopyButtons.add(btn);
  btn.addEventListener('click', onLogCopyButtonClick);
}

function appendCopyLogEntryButton(entry, textOrRef) {
  if (!entry) return null;
  if (textOrRef !== undefined) setLogEntryCopyText(entry, textOrRef);
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'log-copy-entry';
  resetLogCopyButton(btn);
  entry.appendChild(btn);
  wireLogCopyButton(entry);
  return btn;
}

function sessionAliasIds(session) {
  if (!session) return [];
  return [session.session_id, session.resume_id, session.backend_session_id, session.intendant_session_id]
    .map(id => String(id || '').trim())
    .filter(Boolean);
}

function normalizeSessionSource(raw) {
  const v = String(raw || '').trim().toLowerCase();
  if (!v) return '';
  if (v === 'session' || v === 'intendant') return 'intendant';
  return normalizeAgentId(v) || v;
}

function sessionIdentityMatches(session, sessionId, source = '') {
  if (!session || !sessionId) return false;
  const sid = String(sessionId || '').trim();
  if (!sessionAliasIds(session).includes(sid)) {
    return false;
  }
  const normalizedSource = normalizeSessionSource(source);
  if (!normalizedSource) return true;
  return [
    session.source || 'intendant',
    session.backend_source,
    session.backendSource,
  ]
    .map(normalizeSessionSource)
    .some(candidate => candidate === normalizedSource);
}

function applySessionRenameToUi(sessionId, source, name) {
  const sid = String(sessionId || '').trim();
  const displayName = compactSessionText(name);
  if (!sid || !displayName) return;
  const normalizedSource = normalizeSessionSource(source);
  const aliasIds = new Set([sid]);
  for (const session of _cachedSessions) {
    if (sessionIdentityMatches(session, sid, normalizedSource)) {
      session.name = displayName;
      sessionAliasIds(session).forEach(id => {
        const alias = String(id || '').trim();
        if (alias) aliasIds.add(alias);
      });
    }
  }
  if (currentSessionDetail && sessionIdentityMatches(currentSessionDetail, sid, normalizedSource)) {
    sessionAliasIds(currentSessionDetail).forEach(id => {
      if (id) aliasIds.add(id);
    });
  }
  aliasIds.forEach(id => {
    const previous = sessionMetadataById.get(id) || {};
    sessionMetadataById.set(id, {
      ...previous,
      name: displayName,
      ...(normalizedSource ? { source: normalizedSource } : {}),
    });
    updateSessionWindow(id, { name: displayName, source: normalizedSource || undefined });
    refreshSessionIdentityLabels(id);
  });
  if (currentSessionDetail && sessionIdentityMatches(currentSessionDetail, sid, normalizedSource)) {
    currentSessionDetail = { ...currentSessionDetail, name: displayName };
    renderSessionDetailTitle(currentSessionDetail);
  }
  if (sessionsLoaded) _refilterSessions();
}

function sessionRenameIds() {
  if (!sessionRenameEditing) return [];
  return [
    sessionRenameEditing.sessionId,
    sessionRenameEditing.backendSessionId,
  ].map(id => String(id || '').trim()).filter(Boolean);
}

function closeSessionRenameModalIfMatches(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid || !sessionRenameIds().includes(sid)) return;
  closeSessionRenameModal();
}

function showSessionRenameStatus(message, kind = '', sessionId = '') {
  if (sessionId) {
    const sid = String(sessionId || '').trim();
    if (sid && !sessionRenameIds().includes(sid)) return;
  }
  const status = document.getElementById('session-rename-status');
  if (!status) return;
  status.className = 'session-config-status' + (kind ? ` ${kind}` : '');
  status.textContent = message || '';
}

function closeSessionRenameModal() {
  const modal = document.getElementById('session-rename-modal');
  if (modal) modal.style.display = 'none';
  sessionRenameEditing = null;
  showSessionRenameStatus('');
}

function requestSessionRename(sessionOrId, sourceArg = '', opts = {}) {
  const session = typeof sessionOrId === 'object'
    ? sessionOrId
    : { session_id: sessionOrId, source: sourceArg };
  const sid = String(session?.session_id || session?.resume_id || '').trim();
  if (!sid) {
    showControlToast('error', 'Rename session failed: session ID is missing');
    return false;
  }
  // Host-scoped rename (RC-C1): when the card belongs to a peer host,
  // the save dispatch routes through api_peer_session_control instead
  // of the local lane.
  const renameHostId = String(opts.hostId || '').trim();
  const source = String(sourceArg || session.source || 'intendant').trim();
  const cached = sessionMetadataById.get(sid) || {};
  const backendSessionId = String(
    session.backend_session_id ||
    session.backendSessionId ||
    cached.backendSessionId ||
    ''
  ).trim();
  const backendSource = String(
    session.backend_source ||
    session.backendSource ||
    cached.backendSource ||
    ''
  ).trim();
  const effectiveSource = backendSource || source;
  const currentName = compactSessionText(session.name || cached.name);
  sessionRenameEditing = {
    sessionId: sid,
    source: effectiveSource,
    backendSessionId,
    hostId: renameHostId,
  };
  const sessionInput = document.getElementById('session-rename-session');
  if (sessionInput) {
    sessionInput.value = sid;
    sessionInput.title = sid;
  }
  const nameInput = document.getElementById('session-rename-name');
  if (nameInput) {
    nameInput.value = currentName;
    nameInput.title = currentName;
  }
  showSessionRenameStatus('');
  const modal = document.getElementById('session-rename-modal');
  if (modal) modal.style.display = 'flex';
  setTimeout(() => {
    const input = document.getElementById('session-rename-name');
    if (!input) return;
    input.focus();
    input.select();
  }, 0);
  return true;
}

function saveSessionRenameModal() {
  if (!sessionRenameEditing || !app) return;
  const name = document.getElementById('session-rename-name')?.value.trim() || '';
  if (!name) {
    showSessionRenameStatus('Session name is required.', 'error');
    return;
  }
  showSessionRenameStatus('Saving...');
  const message = {
    action: 'rename_session',
    session_id: sessionRenameEditing.sessionId,
    source: sessionRenameEditing.source,
    ...(sessionRenameEditing.backendSessionId ? { backend_session_id: sessionRenameEditing.backendSessionId } : {}),
    name,
  };
  if (sessionRenameEditing.hostId) {
    // Peer-hosted session: the rename is authorized and applied by the
    // peer; its result reaches us as a folded session_updated (no local
    // rename-result echo), so close optimistically on accept.
    const hostId = sessionRenameEditing.hostId;
    daemonApi
      .request('api_peer_session_control', { peer_id: hostId, message })
      .then(resp => {
        if (resp.ok) {
          closeSessionRenameModal();
          showControlToast('info', 'Rename sent — the peer applies it.');
          if (typeof loadSessions === 'function') loadSessions({ force: true });
        } else {
          const detail = resp.body && resp.body.error ? ` — ${resp.body.error}` : '';
          showSessionRenameStatus(`Peer refused (${resp.status})${detail}`, 'error');
        }
      })
      .catch(err => {
        showSessionRenameStatus(`Could not reach the peer: ${err?.message || err}`, 'error');
      });
    return;
  }
  dispatchControlMsg(message);
}

// Index over _cachedSessions for O(1) any-id lookups. Every mutation site
// reassigns the array (never splices in place), so the array's reference
// identity doubles as the invalidation key. Station snapshot builds call
// this hundreds of times per pass; the previous linear scan made each
// build O(sessions²) — multi-second stalls at a few hundred sessions.
let _cachedSessionIndex = null;
let _cachedSessionIndexFor = null;

function findCachedSessionByAnyId(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  if (_cachedSessionIndexFor !== _cachedSessions) {
    _cachedSessionIndex = new Map();
    for (const session of _cachedSessions || []) {
      if (!session) continue;
      for (const id of [
        session.session_id,
        session.resume_id,
        session.backend_session_id,
        session.intendant_session_id,
      ]) {
        const key = String(id || '').trim();
        // First match wins, matching the old Array.find semantics.
        if (key && !_cachedSessionIndex.has(key)) _cachedSessionIndex.set(key, session);
      }
    }
    _cachedSessionIndexFor = _cachedSessions;
  }
  return _cachedSessionIndex.get(sid) || null;
}

function sessionConfigSource(meta = {}) {
  return normalizeAgentId(
    meta.backendSource ||
    meta.backend_source ||
    meta.configuredSource ||
    meta.configured_source ||
    meta.backendSourceLabel ||
    meta.backend_source_label ||
    meta.source ||
    meta.source_label ||
    meta.sourceLabel ||
    ''
  );
}

function sessionConfigCommand(meta = {}) {
  const command = String(meta.agentCommand || meta.agent_command || '').trim();
  if (command) return command;
  // The codex_command fields are codex-only; for any other source they can
  // only be cross-session contamination, never this session's binary.
  if (sessionConfigSource(meta) !== 'codex') return '';
  return String(
    meta.codexCommand ||
    meta.codex_command ||
    meta.capabilities?.codexCommand ||
    meta.capabilities?.codex_command ||
    ''
  ).trim();
}

function sessionConfigManagedMode(meta = {}) {
  const mode = String(
    meta.codexManagedContext ||
    meta.codex_managed_context ||
    meta.capabilities?.codexManagedContext ||
    meta.capabilities?.codex_managed_context ||
    ''
  ).trim();
  return mode === 'managed' ? 'managed' : 'vanilla';
}

function normalizeOptionalCodexSandbox(mode) {
  const v = String(mode || '').trim();
  return ['workspace-write', 'danger-full-access', 'read-only'].includes(v) ? v : '';
}

function normalizeOptionalCodexApprovalPolicy(policy) {
  const v = String(policy || '').trim();
  return ['on-request', 'never', 'untrusted'].includes(v) ? v : '';
}

function sessionConfigExplicitSandboxMode(meta = {}) {
  return normalizeOptionalCodexSandbox(
    meta.codexSandbox ||
    meta.codex_sandbox ||
    ''
  );
}

function sessionConfigExplicitApprovalPolicy(meta = {}) {
  return normalizeOptionalCodexApprovalPolicy(
    meta.codexApprovalPolicy ||
    meta.codex_approval_policy ||
    ''
  );
}

// Explicitly pinned per-session managed-context value ('' = no pin, i.e.
// inherit the global default). Unlike sessionConfigManagedMode this never
// falls back to capabilities or coerces unknown to 'vanilla' — it seeds the
// launch-config selects, where defaulting to 'vanilla' would re-pin vanilla
// into the session overlay on the next save.
function sessionConfigExplicitManagedMode(meta = {}) {
  const mode = String(
    meta.codexManagedContext ||
    meta.codex_managed_context ||
    ''
  ).trim();
  return mode === 'managed' || mode === 'vanilla' ? mode : '';
}

function sessionConfigExplicitArchiveMode(meta = {}) {
  return normalizeContextArchiveModeOptional(
    meta.codexContextArchive ||
    meta.codex_context_archive ||
    ''
  );
}

function sessionConfigSandboxMode(meta = {}) {
  return normalizeCodexSandbox(
    sessionConfigExplicitSandboxMode(meta) ||
    meta.capabilities?.codexSandbox ||
    meta.capabilities?.codex_sandbox ||
    controlCodexConfig.sandbox ||
    'workspace-write'
  );
}

function sessionConfigApprovalPolicy(meta = {}) {
  return normalizeCodexApprovalPolicy(
    sessionConfigExplicitApprovalPolicy(meta) ||
    meta.capabilities?.codexApprovalPolicy ||
    meta.capabilities?.codex_approval_policy ||
    controlCodexConfig.approval_policy ||
    'on-request'
  );
}
