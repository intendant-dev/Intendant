// ── UiCommand Processor ──
function processCommands(cmds) {
  if (!Array.isArray(cmds)) return;
  const previousLogReplayBatch = logReplayAppendBatch;
  const createdLogReplayBatch = processingLogReplay && !logReplayAppendBatch;
  if (createdLogReplayBatch) logReplayAppendBatch = createLogReplayAppendBatch();
  let pendingStatusPhaseGuard = null;
  try {
    for (const c of cmds) {
      if (c.cmd !== 'update_status_bar' && c.cmd !== 'set_phase') {
        pendingStatusPhaseGuard = null;
      }
      // Per-command isolation: sibling commands in a batch are independent
      // renders — one throwing handler (e.g. a missing DOM node after a
      // shell-markup change) must not eat the rest of the batch.
      try {
      switch (c.cmd) {
      case 'add_log_entry':
        maybeFailNewSessionSpawnFromLog(c);
        stationPushLogEvent(c);
        renderLogEntry(c);
        applyThreadHistoryChangeSet(c);
        stationScheduleUpdate();
        break;
      case 'mark_activity_context_rewind':
        flushLogReplayAppendBatch();
        if (!applyThreadHistoryChangeSet(c)) {
          markActivityContextRewind(c.session_id, c.user_turn_index, c.turns_removed);
        }
        break;
      case 'user_message_edit_status':
        handleUserMessageEditStatus(c);
        break;
      case 'user_message_rewind':
        handleUserMessageRewind(c);
        break;
      case 'clear_logs':
        flushLogReplayAppendBatch();
        clearLogs({ clearSessionWindows: !processingLogReplay });
        stationClearLogState();
        stationScheduleUpdate();
        break;
      case 'add_turn_separator':
        flushLogReplayAppendBatch();
        renderTurnSeparator(c.turn);
        break;
      case 'update_status_bar':
        if (!processingLogReplay) {
          recordRecentSessionStatusPhase(c.session_id, c.phase);
          applyServerPhaseToSessionWindow(c.session_id, c.phase);
        }
        pendingStatusPhaseGuard = { allow: shouldApplyStatusPhaseForSession(c.session_id) };
        updateStatusBar(c);
        stationScheduleUpdate();
        break;
      case 'set_phase': {
        const guard = pendingStatusPhaseGuard;
        pendingStatusPhaseGuard = null;
        if (guard && !guard.allow) break;
        setPhase(c.phase);
        break;
      }
      case 'show_approval': showApproval(c.id, c.command, c.category, c.session_id); break;
      case 'hide_approval': clearPendingApproval(); hidePanel('approval-panel'); break;
      case 'show_user_question': showUserQuestion(c.id, c.questions, c.session_id, c.expires_at_ms, c.held); break;
      case 'show_human_input': showHumanInput(c.question); break;
      case 'hide_human_input': hidePanel('human-panel'); break;
      case 'hide_all_panels': hideAllPanels(); break;
      case 'update_usage':
        cacheSessionUsage(c);
        // Cache the payload under the self host so the Stats host
        // picker can re-render it on demand. Only drive the live
        // rendering path when the picker is on self (or unset) — when
        // the user is viewing a secondary's stats, primary updates
        // silently refresh the cache without stomping the view.
        hostStatsCache.set(selfPeerId, c);
        if (isStatsShowingSelf()) {
          renderUsageTab(c);
          if (activeTab === 'stats') {
            const statsHost = currentStatsHostKey();
            if (!Array.isArray(cachedStatsSessions(statsHost))) {
              loadAllSessionsUsage(statsHost, { force: false });
            }
          }
        }
        updateTickerFromUsage(c);
        renderForegroundSessionUsage();
        stationScheduleUpdate();
        break;
      case 'add_display':
        addDisplaySlot(c.display_id, c.width, c.height);
        stationScheduleUpdate();
        break;
      case 'add_recording': addRecordingStream(c.stream_name); break;
      case 'remove_recording': removeRecordingStream(c.stream_name); break;
      case 'delete_recording': deleteRecordingStream(c.stream_name); break;
      case 'recording_error': /* logged via add_log_entry */ break;
      case 'session_started':
        onSessionStarted(c.session_id, c.task, { replayed: !!c.replayed });
        stationScheduleUpdate();
        break;
      case 'session_relationship':
        applySessionRelationship(c);
        stationPushSessionRelationshipActivity(c);
        break;
      case 'session_capabilities': applySessionCapabilities(c); break;
      case 'session_goal': applySessionGoal(c); break;
      case 'session_pr_published': applySessionPrPublished(c); break;
      case 'session_vitals': applySessionVitals(c); break;
      case 'session_attached':
        onSessionAttached(c.session_id, c.source);
        stationScheduleUpdate();
        break;
      case 'session_ended':
        onSessionEnded(c.session_id, c.reason, c.error_kind);
        stationScheduleUpdate();
        break;
      case 'external_agent_changed': updateStatusBar({ external_agent: c.agent }); break;
      case 'debug_screen_ready': onDebugScreenReady(c.display_id); break;
      case 'debug_screen_torn_down': onDebugScreenTornDown(); break;
      case 'show_badge': showBadge(c.tab, c.text); break;
      case 'hide_badge': hideBadge(c.tab); break;
      case 'set_connected':
        if (dashboardConnectModeEnabled()) {
          setConnectEventStatus(
            dashboardTransport?.canUseRpc?.() ? 'ok' : 'warn',
            'Dashboard events are routed by the Connect WebRTC tunnel in public-origin mode'
          );
        } else {
          setServerWebSocketStatus(c.connected);
        }
        break;
      case 'file_changed':
        onFileChanged(c.path, c.kind, c.lines_added, c.lines_removed);
        break;
      case 'upload_ready':
        onUploadReady(c.descriptor, { fromBroadcast: true });
        break;
      case 'upload_deleted':
        onUploadDeleted(c.id);
        break;
      case 'history_changed':
        // Session history changed (snapshot / rollback / redo / prune).
        // Re-fetch the authoritative timeline and file list. Rollback/redo
        // rewrites files while suppressing duplicate watcher events, so the
        // Changes pane must refresh from the API instead of waiting for fs
        // notifications.
        refreshHistory();
        refreshChangesList({
          selectFirst: activeActivitySubtab === 'changes',
          refreshActive: !!activeChangesFile,
          quiet: true,
        });
        break;
      case 'session_vcs_changed':
        onSessionVcsChanged(c);
        break;
      case 'claude_config_changed':
        applyClaudeConfigChanged(c);
        break;
      case 'codex_config_changed':
        applyCodexConfigChanged(c);
        break;
      case 'kimi_config_changed':
        applyKimiConfigChanged(c);
        break;
      case 'codex_thread_action_requested':
        handleCodexThreadActionRequested(c);
        break;
      case 'codex_thread_action_result':
        handleCodexThreadActionResult(c);
        break;
      case 'session_rename_result':
        handleSessionRenameResult(c);
        break;
      case 'session_fork_result':
        handleSessionForkResult(c);
        break;
      // Peer registry push events. The peer payload is a `PeerSnapshot`
      // (same shape `refreshPeersFromApi` builds entries from), so we
      // funnel through the shared upsert/remove helpers — one code path
      // applies API entries and pushed deltas identically.
      case 'peer_added':
        upsertDaemonFromSnapshot(c.peer);
        stationScheduleUpdate();
        break;
      // peer_state_changed must NOT insert an unknown id — see
      // updateDaemonSnapshot for why (race with remove_peer's
      // trailing observer events).
      case 'peer_state_changed':
        updateDaemonSnapshot(c.peer);
        stationScheduleUpdate();
        break;
      case 'peer_removed':
        removeDaemonById(c.id);
        stationScheduleUpdate();
        break;
      // Mid-turn steer lifecycle: pending (just sent), accepted
      // (backend/runtime accepted it), queued (Intendant fallback),
      // delivered (agent got it).
      case 'steer_status_update':
        onSteerStatusUpdate(c.id, c.text, c.status, c.reason, { sessionId: c.session_id || c.sessionId });
        break;
      case 'follow_up_status':
        handleFollowUpStatusUpdate(c);
        break;
      // Per-peer event stream (phase B of the secondary migration).
      // Each command carries `host_id` as a typed field so we route
      // straight to the per-peer surfaces without the legacy
      // `c.host_id = hostId` mutation hack from the secondary path.
      case 'peer_log':
        {
        const peerEntry = {
          cmd: 'add_log_entry',
          host_id: c.host_id,
          ts: c.ts,
          level: c.level,
          source: c.source,
          content: c.content,
        };
        stationPushLogEvent(peerEntry);
        renderLogEntry(peerEntry);
        stationScheduleUpdate();
        }
        break;
      case 'peer_usage': {
        // Translate the lean PeerEvent::Usage snapshot into the
        // legacy UpdateUsage shape that the Stats tab's existing
        // renderer (renderUsageTab) consumes. Same cache + render
        // call as the secondary path used to do, but sourced from
        // the push pipeline. This is what closes out phase B by
        // making Stats per-peer work without the WASM secondary
        // connection.
        const fakeUsage = peerSnapshotToUpdateUsage(c.snapshot);
        hostStatsCache.set(c.host_id, fakeUsage);
        if (activeStatsHost === c.host_id) renderUsageTab(fakeUsage);
        stationScheduleUpdate();
        break;
      }
      case 'peer_approval_requested':
        // RC-C2: peer approvals are first-class in the merged rail —
        // the peers-panel fold, the bottom approval panel/queue, and
        // the attention center, all keyed (host, id) since approval
        // ids are per-daemon counters that collide across daemons.
        addPendingApproval(c.host_id, c.id, c.command, c.category, c.session_id);
        if (typeof attentionAdd === 'function') {
          attentionAdd('approval', c.session_id, c.id, true, {
            hostId: c.host_id,
            text: c.command || '',
          });
        }
        if (typeof showApproval === 'function') {
          showApproval(c.id, c.command, c.category, c.session_id || '', c.host_id);
        }
        stationScheduleUpdate();
        break;
      case 'peer_approval_resolved':
        removePendingApproval(c.host_id, c.id);
        if (typeof attentionRemove === 'function') {
          attentionRemove('approval', null, c.id, true, 'resolved', c.host_id);
        }
        if (typeof retirePanelPeerApproval === 'function') {
          retirePanelPeerApproval(c.host_id, c.id);
        }
        stationScheduleUpdate();
        break;
      // Folded per-session snapshots from a peer's event stream —
      // upsert/retire on the peer's daemon row (d.sessions); the
      // Station scene renders them as nodes orbiting the peer host.
      // Both helpers schedule the Station refresh themselves.
      case 'peer_session_updated':
        upsertPeerSession(c.host_id, c.session);
        break;
      case 'peer_session_ended':
        removePeerSession(c.host_id, c.session_id);
        break;
      // Folded per-display advertisements from a peer's event stream —
      // change-only, idempotent upserts keyed by display_id. Both
      // helpers re-render the daemons list (which refreshes the Station
      // header peer chips) themselves.
      case 'peer_display_ready':
        upsertPeerDisplay(c.host_id, { display_id: c.display_id, width: c.width, height: c.height });
        break;
      case 'peer_display_removed':
        removePeerDisplay(c.host_id, c.display_id);
        break;
      case 'peer_webrtc_signal':
        // Per-peer WebRTC signaling: route to the matching
        // RTCPeerConnection (keyed by host_id|display_id|session_id)
        // so the browser can complete the offer/answer/ICE handshake
        // and start receiving the peer's display directly. See
        // PeerDisplayConnection / handlePeerWebRtcSignal below.
        handlePeerWebRtcSignal(c.host_id, c.display_id, c.session_id, c.signal);
        break;
      case 'peer_file_transfer_signal':
        handlePeerFileTransferSignal(c.host_id, c.session_id, c.signal);
        break;
      case 'peer_dashboard_control_signal':
        handlePeerDashboardControlSignal(c.host_id, c.session_id, c.signal);
        break;
      }
      } catch (err) {
        console.warn('[ui-command]', c?.cmd || 'unknown command', err);
      }
    }
  } finally {
    if (createdLogReplayBatch) {
      flushLogReplayAppendBatch();
      logReplayAppendBatch = previousLogReplayBatch;
      stationScheduleUpdate();
    }
  }
}

// ── DOM Helpers ──

// ── Changes sub-tab ──

const changedFiles = new Map(); // path -> {kind, lines_added, lines_removed, diff_available, reason, origin}
// Working-tree summary from the last list response: the target
// checkout's uncommitted totals ({checkout, branch, total, listed,
// truncated}) — the same git-status truth the vitals dirty chip counts.
// null until a list response carries one (non-git targets never do).
let changesWorkingTree = null;
let activeChangesFile = null;
let changesRefreshTimer = null;
let changesRefreshSeq = 0;
let changesRenderFrame = null;
let pendingChangesAutoSelect = null;
// Whether the pane's content states a real answer — a parsed list
// response, a delivered daemon error, or the target-mismatch notice.
// False until the FIRST fetch resolves (and again after a bare
// resetChangesPane), so the empty state reads as loading instead of
// claiming "No file changes yet" before anything was actually asked.
let changesListResolved = false;
// One-shot re-arm for a boot whose first fetch failed on the transport
// lane (tunnel not up yet, and no HTTP twin in Connect mode) — the
// refreshControlPane deep-link pattern: poll for a usable tunnel, then
// re-run the activation fetch if the pane still has no answer.
let changesWaitingForTransport = false;

// Split the changed-files map into the session-edit rows and the
// working-tree rows (records the daemon's git lane tagged
// origin:"working_tree" — uncommitted files the session-scoped sources
// don't cover), each sorted by path.
function changesEntriesByOrigin() {
  const session = [];
  const workingTree = [];
  for (const entry of [...changedFiles.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
    ((entry[1] && entry[1].origin === 'working_tree') ? workingTree : session).push(entry);
  }
  return { session, workingTree };
}

// The list pane's honest empty-state line: before the first fetch has
// resolved the pane has no answer to state, so it says loading; after
// that, only claim "no changes" when BOTH the session sources and the
// working tree are empty — and say the working tree is clean when that
// is affirmatively known (total 0 from the same status parse the dirty
// chip counts).
function changesEmptyStateMessage() {
  if (!changesListResolved) return 'Loading changes...';
  if (changesWorkingTree && Number(changesWorkingTree.total) === 0) {
    return 'No file changes yet — the working tree is clean.';
  }
  return 'No file changes yet';
}

// A session's backend reported a commit/push/merge/rebase. The daemon
// side already woke the git prober (the chip arrives via session_vitals);
// here only the Changes file list goes stale — a commit typically empties
// the dirty set — and only file_watcher-covered roots get fs events, so
// external sessions in other checkouts rely on this push to refetch.
function onSessionVcsChanged(c) {
  const eventSid = String((c && c.session_id) || '').trim();
  if (eventSid && !sessionIdTargetsCurrentChanges(eventSid)) return;
  refreshChangesList({
    selectFirst: activeActivitySubtab === 'changes',
    refreshActive: !!activeChangesFile,
    quiet: true,
  });
}

// Whether an event stamped with this session id concerns the session the
// Changes pane currently targets (the selected session or its backend /
// intendant aliases — events may carry either member of the identity
// group).
function sessionIdTargetsCurrentChanges(eventSid) {
  const sid = String(currentSessionFullId || foregroundSessionFullId || '').trim();
  if (!sid) return false;
  if (eventSid === sid) return true;
  const meta = sessionMetadataById.get(sid) || {};
  const backendId = String(meta.backendSessionId || meta.backend_session_id || '').trim();
  const intendantId = String(meta.intendantSessionId || meta.intendant_session_id || '').trim();
  return (!!backendId && eventSid === backendId) || (!!intendantId && eventSid === intendantId);
}

function onFileChanged(path, kind, linesAdded, linesRemoved) {
  // Watcher push events are session edits by definition (only the
  // session's tracked root gets fs events) — a path previously listed
  // from the working-tree lane upgrades to a session edit here, and the
  // next list refresh re-derives both realms from the daemon.
  changedFiles.set(path, { kind, lines_added: linesAdded, lines_removed: linesRemoved, origin: 'session' });
  if (isChangesSubtabActive() && !activeChangesFile) {
    pendingChangesAutoSelect = path;
  }
  queueChangesFileListRender();
  scheduleChangesRefresh();
  stationScheduleUpdate();
}

function queueChangesFileListRender() {
  if (changesRenderFrame) return;
  changesRenderFrame = requestAnimationFrame(() => {
    changesRenderFrame = null;
    renderChangesFileList();
    updateChangesBadge();
    stationScheduleUpdate();
    if (
      pendingChangesAutoSelect
      && isChangesSubtabActive()
      && !activeChangesFile
      && changedFiles.has(pendingChangesAutoSelect)
    ) {
      const path = pendingChangesAutoSelect;
      pendingChangesAutoSelect = null;
      selectChangesFile(path);
    } else {
      pendingChangesAutoSelect = null;
    }
  });
}

function isChangesSubtabActive() {
  const activeBtn = document.querySelector('#activity-subtabs .subtab-btn.active');
  return !!activeBtn && activeBtn.dataset.activityTab === 'changes';
}

function updateChangesBadge() {
  const badge = document.getElementById('badge-changes');
  if (!badge) return;
  if (changedFiles.size > 0 && !isChangesSubtabActive()) {
    badge.textContent = changedFiles.size;
    badge.style.display = '';
  } else {
    badge.textContent = '';
    badge.style.display = 'none';
  }
}

function changesStatsHtml(info) {
  if (info.diff_available === false) {
    return '<span class="changes-stats">no text diff</span>';
  }
  return `<span class="changes-stats">+${info.lines_added} &minus;${info.lines_removed}</span>`;
}

function changesFileEntryHtml(path, info) {
  const active = path === activeChangesFile ? ' active' : '';
  const workingTree = info.origin === 'working_tree' ? ' working-tree' : '';
  const initial = info.kind === 'created' ? 'A'
    : info.kind === 'deleted' ? 'D'
    : info.kind === 'external' ? 'X'
    : 'M';
  const badge = `<span class="kind-badge ${info.kind}">${initial}</span>`;
  const stats = changesStatsHtml(info);
  const parts = path.split('/');
  const name = parts.pop();
  const dir = parts.length > 0 ? parts.join('/') + '/' : '';
  return `<button type="button" class="changes-file-entry${workingTree}${active}" data-path="${escapeHtml(path)}" title="${escapeHtml(path)}">`
    + `${badge}<span class="changes-file-name">${escapeHtml(name)}</span>${stats}`
    + `<span class="changes-file-dir">${escapeHtml(dir)}</span></button>`;
}

function renderChangesFileList(emptyMessage = null) {
  const container = document.getElementById('changes-file-list');
  if (!container) return;
  if (changedFiles.size === 0) {
    const message = emptyMessage || changesEmptyStateMessage();
    container.innerHTML = `<div class="changes-empty">${escapeHtml(message)}</div>`;
    return;
  }
  const { session, workingTree } = changesEntriesByOrigin();
  const rows = (entries) => entries.map(([path, info]) => changesFileEntryHtml(path, info)).join('');
  let html;
  if (workingTree.length === 0) {
    // Session edits only — the classic single-list look.
    html = rows(session);
  } else {
    // Two realms on one pane, each labeled: the session's own tracked
    // edits, then the checkout's uncommitted set (the dirty chip's
    // count). The session realm states its own emptiness so an empty
    // edit stream never contradicts a populated working tree.
    const summary = changesWorkingTree || {};
    const total = Number(summary.total) || workingTree.length;
    const checkout = String(summary.checkout || '').trim();
    const headTitle = 'Files with uncommitted git changes in '
      + (checkout || 'the session’s checkout')
      + ' — the working tree the dirty indicator counts. Not necessarily edited by this session.';
    html = '<div class="changes-section-label">Session edits</div>'
      + (session.length
        ? rows(session)
        : '<div class="changes-empty-note">No edits tracked from this session yet.</div>')
      + `<div class="changes-section-label" title="${escapeHtml(headTitle)}">Uncommitted in working tree`
      + `<span class="changes-section-count">${total}</span>`
      + (checkout ? `<span class="changes-section-checkout">${escapeHtml(checkout)}</span>` : '')
      + '</div>'
      + rows(workingTree);
    if (total > workingTree.length) {
      const note = summary.truncated
        ? `Showing the first ${workingTree.length} of ${total} uncommitted files.`
        : `${total - workingTree.length} of ${total} uncommitted file${total === 1 ? '' : 's'} appear${total - workingTree.length === 1 ? 's' : ''} under session edits.`;
      html += `<div class="changes-empty-note">${escapeHtml(note)}</div>`;
    }
  }
  container.innerHTML = html;
  container.querySelectorAll('.changes-file-entry').forEach(entry => {
    entry.addEventListener('click', () => selectChangesFile(entry.dataset.path || ''));
  });
}

function resetChangesPane(message = null) {
  if (changesRenderFrame) {
    cancelAnimationFrame(changesRenderFrame);
    changesRenderFrame = null;
  }
  pendingChangesAutoSelect = null;
  changedFiles.clear();
  changesWorkingTree = null;
  activeChangesFile = null;
  // A bare reset (session switch, bootstrap replay) returns the pane to
  // the pre-answer state — the next default render says loading until a
  // fetch resolves. An explicit message (load errors, tracking
  // unavailable) IS the pane's answer and renders verbatim.
  changesListResolved = !!message;
  const text = message || changesEmptyStateMessage();
  renderChangesFileList(text);
  renderChangesDiffHeader(null);
  const content = document.getElementById('changes-diff-content');
  if (content) content.innerHTML = `<span class="changes-empty">${escapeHtml(text)}</span>`;
  updateChangesBadge();
  stationScheduleUpdate();
}

function renderChangesDiffHeader(path, info, stateText = '') {
  const header = document.getElementById('changes-diff-header');
  if (!header) return;
  if (!path) {
    header.textContent = 'Select a file to view changes';
    return;
  }
  const meta = info ? `+${info.lines_added} / -${info.lines_removed}` : stateText;
  const resolvedMeta = info && info.diff_available === false ? 'No text diff' : meta;
  header.innerHTML = `<span class="changes-diff-path" title="${escapeHtml(path)}">${escapeHtml(path)}</span>`
    + (resolvedMeta ? `<span class="changes-diff-meta">${escapeHtml(resolvedMeta)}</span>` : '');
}

// Unwrap a facade envelope from fetchChangesResponse: delivered errors
// surface as data.error (the endpoint's structured shape) or the HTTP
// status; the list shape is a bare array and passes through untouched.
async function parseChangesResponse(resp) {
  const data = (resp.body && typeof resp.body === 'object') ? resp.body : {};
  if (!resp.ok || data.error) {
    throw new Error(data.error || `HTTP ${resp.status}`);
  }
  return data;
}

function normalizeChangesRootPath(value) {
  return String(value || '').trim().replace(/[\\/]+$/, '');
}

function currentChangesTargetMismatchReason() {
  const sid = String(currentSessionFullId || foregroundSessionFullId || '').trim();
  if (!sid) return '';
  const meta = sessionMetadataById.get(sid) || {};
  const win = sessionWindows.get(sid) || null;
  const source = externalSourceForSessionWindow(sid, win)
    || normalizeAgentId(meta.source || meta.backendSource || '');
  if (!source || source === 'intendant') return '';
  if (currentChangesTargetQuery()) return '';

  const trackedRoot = normalizeChangesRootPath(dashboardProjectRoot);
  const targetRoot = normalizeChangesRootPath(meta.projectRoot || meta.cwd);
  if (!trackedRoot || !targetRoot || trackedRoot === targetRoot) return '';

  const sourceLabel = meta.sourceLabel || meta.backendSource || source;
  return `Change tracking is attached to ${compactPathLabel(trackedRoot, true)}, but the selected ${sourceLabel} session is in ${compactPathLabel(targetRoot, true)}.`;
}

function currentChangesTargetQuery() {
  const sid = String(currentSessionFullId || foregroundSessionFullId || '').trim();
  if (!sid) return '';
  const meta = sessionMetadataById.get(sid) || {};
  const win = sessionWindows.get(sid) || null;
  const source = externalSourceForSessionWindow(sid, win)
    || normalizeAgentId(meta.source || meta.backendSource || meta.backend_source || '');

  // Every selected session is targeted — native sessions included. The
  // daemon resolves the session's own checkout (worktree sessions probe
  // their worktree, exactly like the vitals dirty chip); without the id
  // it can only answer from the daemon head session's watcher, which is
  // the wrong root for any other session.
  const params = new URLSearchParams();
  params.set('session_id', sid);
  const backendId = String(meta.backendSessionId || meta.backend_session_id || '').trim();
  const intendantId = String(meta.intendantSessionId || meta.intendant_session_id || '').trim();
  if (backendId) params.set('backend_session_id', backendId);
  if (intendantId) params.set('intendant_session_id', intendantId);
  if (source && source !== 'intendant') params.set('source', source);
  return params.toString();
}

function changesRequestParams(path = '') {
  return {
    path: String(path || ''),
    query: currentChangesTargetQuery(),
  };
}

// Transport F8a: the changes reads ride the daemonApi facade — tunnel
// first, HTTP twin per the GET fallback policy. The descriptor's
// pathSuffix entry rebuilds the /changes/{path} sub-path on the HTTP
// lane (the legacy encodeChangePath/changesRequestUrl builders retired
// onto it); resolves with the facade envelope for parseChangesResponse.
function fetchChangesResponse(path = '') {
  return daemonApi.request('api_session_current_changes', changesRequestParams(path));
}

function showChangesTargetMismatch(message) {
  // The mismatch notice is a stated answer, not a pending fetch.
  changesListResolved = true;
  activeChangesFile = null;
  changedFiles.clear();
  changesWorkingTree = null;
  renderChangesFileList(message || 'Change tracking unavailable for selected target');
  const header = document.getElementById('changes-diff-header');
  if (header) header.textContent = 'Change tracking unavailable';
  const content = document.getElementById('changes-diff-content');
  if (content) {
    content.innerHTML = `<span class="changes-empty">${escapeHtml(message || 'Change tracking unavailable for selected target')}</span>`;
  }
  updateChangesBadge();
  stationScheduleUpdate();
}

async function refreshChangesList(options = {}) {
  const { selectFirst = false, refreshActive = false, quiet = false } = options;
  const seq = ++changesRefreshSeq;
  const targetMismatch = currentChangesTargetMismatchReason();
  if (targetMismatch) {
    showChangesTargetMismatch(targetMismatch);
    return;
  }
  try {
    const resp = await fetchChangesResponse();
    const data = await parseChangesResponse(resp);
    if (seq !== changesRefreshSeq) return;
    changesListResolved = true;
    changedFiles.clear();
    // List shape: `{files: [...], working_tree: {...}?}` (the envelope);
    // a bare array (the pre-envelope daemon shape) still parses.
    const items = Array.isArray(data) ? data
      : (data && Array.isArray(data.files)) ? data.files
      : [];
    changesWorkingTree = (!Array.isArray(data) && data && typeof data.working_tree === 'object')
      ? data.working_tree
      : null;
    for (const item of items) {
      if (!item || !item.path) continue;
      changedFiles.set(item.path, {
        kind: item.kind || 'modified',
        lines_added: item.lines_added || 0,
        lines_removed: item.lines_removed || 0,
        diff_available: item.diff_available !== false,
        reason: item.reason || '',
        origin: item.origin === 'working_tree' ? 'working_tree' : 'session',
      });
    }

    if (activeChangesFile && !changedFiles.has(activeChangesFile)) {
      activeChangesFile = null;
    }
    renderChangesFileList();
    updateChangesBadge();
    stationScheduleUpdate();

    if (activeChangesFile && refreshActive) {
      await selectChangesFile(activeChangesFile, { skipListRender: true });
    } else if (!activeChangesFile && selectFirst && changedFiles.size > 0) {
      const first = [...changedFiles.keys()].sort((a, b) => a.localeCompare(b))[0];
      await selectChangesFile(first);
    } else if (!activeChangesFile) {
      renderChangesDiffHeader(null);
      const content = document.getElementById('changes-diff-content');
      if (content) {
        const msg = changedFiles.size ? 'Select a file to view changes' : changesEmptyStateMessage();
        content.innerHTML = `<span class="changes-empty">${escapeHtml(msg)}</span>`;
      }
    }
    stationScheduleUpdate();
  } catch (e) {
    if (seq !== changesRefreshSeq) return;
    // A thrown DaemonApiError (any kind but a delivered 'http') is a
    // transport-lane failure; everything else came out of a delivered
    // daemon response (parseChangesResponse's structured error / status
    // shapes).
    const laneFailure = !!(e && e.name === 'DaemonApiError' && e.kind !== 'http');
    // Quiet refreshes keep the previous content on failure — but a pane
    // that has never resolved is only showing the loading placeholder,
    // so a delivered "no" (e.g. the watcher-absent 503) must land as the
    // answer rather than park the loading state forever. A lane failure
    // before the first answer instead arms the tunnel retry: the cold
    // boot's fetch can precede any usable transport.
    if (!quiet || (!changesListResolved && !laneFailure)) {
      resetChangesPane(e.message === 'file watcher not active'
        ? 'Change tracking unavailable'
        : `Unable to load changes: ${e.message}`);
    } else if (!changesListResolved && laneFailure) {
      armChangesTransportRetry();
    }
  }
}

// The subtab-activation fetch — one function so every path that "opens"
// the Changes view (switchActivitySubtab in 48-router-settings.js, the
// bootstrap-replay re-arm in 36-voice-wasm-init.js, the transport retry
// below) runs the identical list + timeline refresh instead of
// hand-rolled copies. refreshHistory is a no-op when the endpoint 404s,
// so a session resumed mid-flight still shows its existing timeline.
function refreshChangesForActivation() {
  refreshChangesList({ selectFirst: true, refreshActive: true, quiet: true });
  if (typeof refreshHistory === 'function') refreshHistory();
}

// Deep links (#activity/changes) activate the subtab during initial
// route apply, before the dashboard tunnel is constructed — and in
// Connect mode there is no HTTP twin to fall back to, so that first
// fetch fails on the lane. Poll briefly for a usable tunnel (the
// refreshControlPane deep-link pattern) and re-run the activation fetch
// once, unless something else resolved the pane meanwhile.
function armChangesTransportRetry() {
  if (changesWaitingForTransport) return;
  changesWaitingForTransport = true;
  const retry = () => {
    if (changesListResolved) {
      changesWaitingForTransport = false;
      return;
    }
    if (dashboardControlTransport && dashboardControlTransport.canUseRpc()) {
      changesWaitingForTransport = false;
      if (isChangesSubtabActive()) refreshChangesForActivation();
      return;
    }
    setTimeout(retry, 250);
  };
  setTimeout(retry, 250);
}

function scheduleChangesRefresh() {
  if (changesRefreshTimer) clearTimeout(changesRefreshTimer);
  changesRefreshTimer = setTimeout(() => {
    changesRefreshTimer = null;
    refreshChangesList({ refreshActive: !!activeChangesFile, quiet: true });
  }, 250);
}

async function selectChangesFile(path, options = {}) {
  if (!path) return;
  activeChangesFile = path;
  if (!options.skipListRender) renderChangesFileList();
  stationScheduleUpdate();
  const content = document.getElementById('changes-diff-content');
  if (!content) return;
  renderChangesDiffHeader(path, changedFiles.get(path), 'Loading');
  content.innerHTML = '<span class="changes-empty">Loading...</span>';
  try {
    const resp = await fetchChangesResponse(path);
    const data = await parseChangesResponse(resp);
    if (path !== activeChangesFile) return;
    if (changedFiles.has(path)) {
      const prev = changedFiles.get(path);
      changedFiles.set(path, {
        kind: data.kind || prev.kind,
        lines_added: data.lines_added || 0,
        lines_removed: data.lines_removed || 0,
        diff_available: data.diff_available !== false,
        reason: data.reason || '',
        origin: prev.origin || (data.origin === 'working_tree' ? 'working_tree' : 'session'),
      });
      renderChangesFileList();
      stationScheduleUpdate();
    }
    renderChangesDiffHeader(path, changedFiles.get(path));
    if (data.diff_available === false) {
      const reason = data.reason || 'Textual diff is unavailable for this file.';
      content.innerHTML = `<span class="changes-empty">${escapeHtml(reason)}</span>`;
      return;
    }
    content.innerHTML = renderDiffLines(data.diff || '', path);
  } catch (e) {
    if (path !== activeChangesFile) return;
    renderChangesDiffHeader(path, changedFiles.get(path), 'Error');
    content.innerHTML = `<span class="changes-empty">Error: ${escapeHtml(e.message)}</span>`;
    stationScheduleUpdate();
  }
}
window.selectChangesFile = selectChangesFile;

// ── Timeline (rollback / redo / prune) ──
//
// Backend exposes the session's round-level history at
// `GET /api/session/current/history` and lets the user rewind /
// fast-forward / drop abandoned branches via POST endpoints. The UI is
// intentionally thin: we refetch-and-render on every change rather than
// trying to reconstruct the timeline from event deltas, so the server
// remains the single source of truth.
//
// Lifecycle:
// - WASM raises `UiCommand::HistoryChanged` in response to
//   snapshot_created / rolled_back / redone / history_pruned events.
// - processCommands -> refreshHistory() -> fetch + renderTimeline.
// - On initial Changes-tab open we also call refreshHistory() so a
//   session resumed mid-flight shows its existing timeline immediately.

let historyCache = null;

async function refreshHistory() {
  if (currentChangesTargetMismatchReason()) {
    historyCache = null;
    const wrap = document.getElementById('changes-timeline');
    if (wrap) wrap.style.display = 'none';
    return;
  }
  try {
    // Transport F8a: facade GET twin (tunnel first, HTTP fallback).
    const r = await daemonApi.request('api_session_current_history', {});
    if (!r.ok) {
      // Older sessions or sessions without history support return 404.
      // Hide the timeline rather than showing a confusing error.
      historyCache = null;
      const wrap = document.getElementById('changes-timeline');
      if (wrap) wrap.style.display = 'none';
      return;
    }
    historyCache = r.body;
    renderTimeline();
  } catch (e) {
    // Network error — stay silent; the WS event for the next mutation
    // will re-trigger us and the user can still navigate the UI.
    historyCache = null;
  }
}
window.refreshHistory = refreshHistory;

function renderTimeline() {
  const wrap = document.getElementById('changes-timeline');
  if (!wrap) return;
  if (!historyCache) {
    wrap.style.display = 'none';
    return;
  }
  const rounds = Array.isArray(historyCache.rounds) ? historyCache.rounds : [];
  if (rounds.length === 0) {
    wrap.style.display = 'none';
    return;
  }
  wrap.style.display = '';
  const current = historyCache.current_head_id;
  const currentIdx = rounds.findIndex(r => r.id === current);
  const container = document.getElementById('timeline-rounds');
  if (container) {
    container.innerHTML = rounds.map((r, i) => {
      const cls = i === currentIdx ? 'current'
                  : (currentIdx >= 0 && i > currentIdx) ? 'future'
                  : '';
      const filesN = Array.isArray(r.files_changed) ? r.files_changed.length : 0;
      const summary = (r.summary || '').toString();
      const tipSummary = summary.length > 80 ? summary.slice(0, 80) + '...' : summary;
      const sumPart = tipSummary ? ` \u2014 ${tipSummary}` : '';
      const tip = `Round ${r.id}${sumPart} \u2014 ${filesN} file${filesN === 1 ? '' : 's'} changed`;
      return `<div class="timeline-round ${cls}" title="${escapeHtml(tip)}" onclick="doRollback(${r.id})">`
        + `<span class="round-id">#${r.id}</span>`
        + `<span class="round-files">${filesN} file${filesN === 1 ? '' : 's'}</span>`
        + `</div>`;
    }).join('');
  }

  // Redo is only meaningful after a rollback — current_head must exist
  // and not be the last recorded round.
  const redoBtn = document.getElementById('redo-btn');
  if (redoBtn) {
    redoBtn.disabled = currentIdx < 0 || currentIdx >= rounds.length - 1;
  }

  // Abandoned branches (rolled-back rounds that later drifted from
  // current HEAD). Collapsed by default so the main strip stays compact.
  const abandoned = Array.isArray(historyCache.abandoned_branches)
    ? historyCache.abandoned_branches
    : [];
  const det = document.getElementById('timeline-abandoned');
  if (det) {
    if (abandoned.length === 0) {
      det.style.display = 'none';
    } else {
      det.style.display = '';
      const countEl = document.getElementById('abandoned-count');
      if (countEl) countEl.textContent = String(abandoned.length);
      const listEl = document.getElementById('abandoned-list');
      if (listEl) {
        listEl.innerHTML = abandoned.map((b, i) => {
          const n = Array.isArray(b.rounds) ? b.rounds.length : 0;
          const from = b.branched_from_id != null ? `#${b.branched_from_id}` : '?';
          return `<div class="abandoned-branch">`
            + `<span>Branch ${i + 1}: ${n} round${n === 1 ? '' : 's'} from ${escapeHtml(from)}</span>`
            + `</div>`;
        }).join('');
      }
    }
  }
}

// Clicking a round in the timeline strip routes here, which opens the
// rollback modal rather than immediately POSTing. The modal lets the user
// pick whether to revert files, the conversation, or both — the actual
// request is built and sent in confirmRollback() below.
let pendingRollbackRoundId = null;

function doRollback(roundId) {
  if (!Number.isFinite(roundId)) return;
  openRollbackModal(roundId, `#${roundId}`);
}
window.doRollback = doRollback;

function openRollbackModal(roundId, roundLabel) {
  pendingRollbackRoundId = roundId;
  const labelEl = document.getElementById('rollback-round-label');
  if (labelEl) {
    // Accept either a pre-formatted label or fall back to a short id.
    const fallback = typeof roundId === 'string' ? roundId.substring(0, 8) : String(roundId);
    labelEl.textContent = roundLabel || fallback;
  }
  const filesBox = document.getElementById('rollback-files');
  const convBox = document.getElementById('rollback-conversation');
  if (filesBox) filesBox.checked = true;
  if (convBox) convBox.checked = false;
  updateRollbackWarning();
  const modal = document.getElementById('rollback-modal');
  if (modal) modal.style.display = 'flex';
}
window.openRollbackModal = openRollbackModal;

function closeRollbackModal() {
  pendingRollbackRoundId = null;
  const modal = document.getElementById('rollback-modal');
  if (modal) modal.style.display = 'none';
}
window.closeRollbackModal = closeRollbackModal;

function updateRollbackWarning() {
  const filesEl = document.getElementById('rollback-files');
  const convEl = document.getElementById('rollback-conversation');
  const warn = document.getElementById('rollback-warning');
  const btn = document.getElementById('rollback-confirm-btn');
  if (!filesEl || !convEl || !warn || !btn) return;
  const files = filesEl.checked;
  const conv = convEl.checked;
  if (!files && !conv) {
    warn.textContent = 'Select at least one option to roll back.';
    warn.style.display = '';
    btn.disabled = true;
  } else if (conv && !files) {
    warn.innerHTML = '\u26A0 Reverting conversation without files: the agent will forget what it did, but the file changes remain. Agent may hallucinate about code state.';
    warn.style.display = '';
    btn.disabled = false;
  } else if (files && !conv) {
    warn.innerHTML = '\u26A0 Reverting files without conversation: the agent thinks changes are still applied but they\'re gone. May cause confusion on next turn.';
    warn.style.display = '';
    btn.disabled = false;
  } else {
    warn.style.display = 'none';
    btn.disabled = false;
  }
}
window.updateRollbackWarning = updateRollbackWarning;

// Wire the live warning/disable logic to the checkboxes. The elements live
// in the static modal markup above, so we can bind once at script load.
{
  const filesEl = document.getElementById('rollback-files');
  const convEl = document.getElementById('rollback-conversation');
  if (filesEl) filesEl.addEventListener('change', updateRollbackWarning);
  if (convEl) convEl.addEventListener('change', updateRollbackWarning);
}

let dashboardConfirmPending = null;

function closeDashboardConfirmModal(result = false) {
  const pending = dashboardConfirmPending;
  dashboardConfirmPending = null;
  const modal = document.getElementById('dashboard-confirm-modal');
  if (modal) modal.style.display = 'none';
  if (pending && typeof pending.resolve === 'function') pending.resolve(result);
}
window.closeDashboardConfirmModal = closeDashboardConfirmModal;

function showDashboardConfirm(opts = {}) {
  return new Promise(resolve => {
    if (dashboardConfirmPending) closeDashboardConfirmModal(false);
    dashboardConfirmPending = {
      resolve,
      confirmValue: opts.confirmValue === undefined ? true : opts.confirmValue,
      alternateValue: opts.alternateValue === undefined ? 'alternate' : opts.alternateValue,
    };

    const title = document.getElementById('dashboard-confirm-title');
    const message = document.getElementById('dashboard-confirm-message');
    const warning = document.getElementById('dashboard-confirm-warning');
    const accept = document.getElementById('dashboard-confirm-accept');
    const alternate = document.getElementById('dashboard-confirm-alternate');
    const cancel = document.getElementById('dashboard-confirm-cancel');
    const modal = document.getElementById('dashboard-confirm-modal');

    if (title) title.textContent = opts.title || 'Confirm action';
    if (message) message.textContent = opts.message || '';
    if (warning) {
      const warningText = opts.warning || '';
      warning.textContent = warningText;
      warning.style.display = warningText ? '' : 'none';
    }
    if (accept) {
      accept.textContent = opts.confirmLabel || 'Continue';
      accept.className = 'modal-confirm' + (opts.danger === false ? '' : ' danger');
      accept.title = opts.confirmTitleAttr || '';
    }
    if (alternate) {
      const alternateLabel = opts.alternateLabel || '';
      alternate.textContent = alternateLabel || 'Alternate';
      alternate.className = 'modal-confirm'
        + (opts.alternateDanger === false ? '' : ' danger')
        + (alternateLabel ? '' : ' hidden');
      alternate.title = opts.alternateTitle || '';
    }
    if (cancel) cancel.textContent = opts.cancelLabel || 'Cancel';
    if (modal) {
      modal.style.display = 'flex';
      setTimeout(() => accept?.focus(), 0);
    } else {
      closeDashboardConfirmModal(false);
    }
  });
}
window.showDashboardConfirm = showDashboardConfirm;

let dashboardPromptPending = null;

function closeDashboardPromptModal(result = null) {
  const pending = dashboardPromptPending;
  dashboardPromptPending = null;
  const modal = document.getElementById('dashboard-prompt-modal');
  if (modal) modal.style.display = 'none';
  if (pending && typeof pending.resolve === 'function') pending.resolve(result);
}
window.closeDashboardPromptModal = closeDashboardPromptModal;

function showDashboardPrompt(opts = {}) {
  return new Promise(resolve => {
    if (dashboardPromptPending) closeDashboardPromptModal(null);
    dashboardPromptPending = { resolve };

    const title = document.getElementById('dashboard-prompt-title');
    const label = document.getElementById('dashboard-prompt-label');
    const input = document.getElementById('dashboard-prompt-input');
    const submit = document.getElementById('dashboard-prompt-submit');
    const cancel = document.getElementById('dashboard-prompt-cancel');
    const modal = document.getElementById('dashboard-prompt-modal');

    if (title) title.textContent = opts.title || 'Enter value';
    if (label) label.textContent = opts.label || 'Value';
    if (input) {
      input.value = opts.initialValue || '';
      input.placeholder = opts.placeholder || '';
      input.rows = opts.multiline === false ? 1 : Number(opts.rows || 3);
      if (Number(opts.maxLength || 0) > 0) input.maxLength = Number(opts.maxLength);
      else input.removeAttribute('maxlength');
      input.dataset.multiline = opts.multiline === false ? 'false' : 'true';
    }
    if (submit) submit.textContent = opts.submitLabel || 'Continue';
    if (cancel) cancel.textContent = opts.cancelLabel || 'Cancel';
    if (modal) {
      modal.style.display = 'flex';
      setTimeout(() => {
        input?.focus();
        input?.select();
      }, 0);
    } else {
      closeDashboardPromptModal(null);
    }
  });
}
window.showDashboardPrompt = showDashboardPrompt;

async function confirmRollback() {
  if (pendingRollbackRoundId === null || pendingRollbackRoundId === undefined) return;
  const roundId = pendingRollbackRoundId;
  const revertFiles = document.getElementById('rollback-files').checked;
  const revertConv = document.getElementById('rollback-conversation').checked;
  closeRollbackModal();
  try {
    const payload = {
      round_id: roundId,
      revert_files: revertFiles,
      revert_conversation: revertConv,
    };
    // Transport F8a: facade POST twin — the verb-derived no-replay policy
    // is the legacy fallbackAfterRpcFailure:false semantics.
    const resp = await daemonApi.request('api_session_current_rollback', payload);
    if (!resp.ok) {
      // Prefer the structured {error} shape the server already uses for
      // this endpoint; fall back to the status for unexpected bodies.
      showControlToast('error', `Rollback failed: ${resp.body?.error || `HTTP ${resp.status}`}`);
    }
    // Success: backend emits `rolled_back` / `conversation_rolled_back`
    // events, the WASM layer raises HistoryChanged, and the UI refreshes.
  } catch (e) {
    showControlToast('error', `Rollback failed: ${e.message || e}`);
  }
}
window.confirmRollback = confirmRollback;

async function doRedo() {
  try {
    // Transport F8a: facade POST twin (verb-derived no-replay policy).
    const r = await daemonApi.request('api_session_current_redo', {});
    if (!r.ok) {
      showControlToast('error', `Redo failed: ${r.body?.error || `HTTP ${r.status}`}`);
    }
  } catch (e) {
    showControlToast('error', `Redo error: ${e.message || e}`);
  }
}
window.doRedo = doRedo;

async function doPrune() {
  const ok = await showDashboardConfirm({
    title: 'Prune abandoned branches',
    message: 'Prune all abandoned branches?',
    warning: 'This frees disk space but cannot be undone.',
    confirmLabel: 'Prune',
  });
  if (!ok) return;
  try {
    // Transport F8a: facade POST twin (verb-derived no-replay policy).
    const r = await daemonApi.request('api_session_current_prune', {});
    if (!r.ok) {
      showControlToast('error', `Prune failed: ${r.body?.error || `HTTP ${r.status}`}`);
      return;
    }
    // History event will redraw; the console line is a belt-and-suspenders
    // confirmation so curious users can verify the server response shape.
    const data = (r.body && typeof r.body === 'object') ? r.body : {};
    if (typeof data.bytes_freed === 'number') {
      const mb = (data.bytes_freed / 1024 / 1024).toFixed(1);
      console.log(`Pruned ${data.branches_removed || 0} branches, ${mb} MB freed`);
    }
  } catch (e) {
    showControlToast('error', `Prune error: ${e.message || e}`);
  }
}
window.doPrune = doPrune;

// ── Control sub-tab ──
//
// Reads the live Codex runtime config from `/api/settings` and dispatches
// `SetCodex*` control messages on change. The backend's control plane
// persists to `intendant.toml` and broadcasts `CodexConfigChanged` back to
// all connected dashboards, so two browsers stay in sync.

let controlClaudeConfig = {
  model: '',
  effort: '',
  permission_mode: 'default',
  allowed_tools: [],
};
let controlCodexConfig = {
  command: 'codex',
  managed_command: '',
  sandbox: null,
  approval_policy: null,
  model: null,
  reasoning_effort: '',
  service_tier: '',
  web_search: false,
  network_access: false,
  writable_roots: [],
  managed_context: 'vanilla',
  context_archive: 'summary',
};
let controlKimiConfig = {
  command: 'kimi',
  model: '',
  thinking: '',
  permission_mode: 'manual',
  plan_mode: false,
  swarm_mode: false,
  // null = native Kimi profile, [] = deliberately no optional tools.
  allowed_tools: null,
};
let controlPiConfig = {
  command: 'pi',
  model: '',
  thinking: '',
  // null = Pi profile defaults, [] = deliberately no tools.
  allowed_tools: null,
};

function normalizeKimiToolNames(value) {
  const values = Array.isArray(value) ? value : String(value || '').split(/[\n,]/);
  const normalized = [];
  for (const candidate of values) {
    const name = String(candidate || '').trim();
    if (name && !normalized.includes(name)) normalized.push(name);
  }
  return normalized;
}

function kimiAllowedToolsFromSettings(settings) {
  if (settings?.kimi_allowed_tools_cleared === true) return null;
  return Array.isArray(settings?.kimi_allowed_tools)
    ? normalizeKimiToolNames(settings.kimi_allowed_tools)
    : null;
}

function piAllowedToolsFromSettings(settings) {
  if (settings?.pi_allowed_tools_cleared === true) return null;
  return Array.isArray(settings?.pi_allowed_tools)
    ? normalizeKimiToolNames(settings.pi_allowed_tools)
    : null;
}

function kimiToolsMode(tools, inheritValue = 'default') {
  if (tools === null || tools === undefined) return inheritValue;
  return tools.length ? 'exact' : 'none';
}

function renderKimiToolsEditor(modeId, toolsId, tools, inheritValue = 'default') {
  const mode = document.getElementById(modeId);
  const input = document.getElementById(toolsId);
  const selected = kimiToolsMode(tools, inheritValue);
  if (mode) mode.value = selected;
  if (input) {
    input.value = Array.isArray(tools) && tools.length ? tools.join('\n') : '';
    input.disabled = selected !== 'exact' || !!mode?.disabled;
  }
}

function readKimiToolsEditor(modeId, toolsId) {
  const mode = document.getElementById(modeId)?.value || 'inherit';
  if (mode === 'default' || mode === 'inherit') return null;
  if (mode === 'none') return [];
  return normalizeKimiToolNames(document.getElementById(toolsId)?.value || '');
}

function sameKimiAllowedTools(left, right) {
  if (left === null || left === undefined) return right === null || right === undefined;
  if (right === null || right === undefined || left.length !== right.length) return false;
  return left.every((name, index) => name === right[index]);
}
// Per-category approval rules (internal-agent autonomy gates). Mirrored from
// /api/settings; live edits dispatch the `set_approval_rule` ControlMsg.
const CONTROL_APPROVAL_CATEGORIES = [
  'file_read', 'file_write', 'file_delete', 'command_exec',
  'network', 'destructive', 'display_control', 'tool_call',
];
let controlApprovalRules = {};
let controlCurrentBackend = null;
let controlBackendActive = false;
const controlAppliesBaseText = 'changes apply on next task';
let newSessionConfiguredAgent = '';
// Billing options come from the daemon. An older/unreachable daemon must
// never present a switch that its launch protocol cannot honor.
let claudeAuthModes = [];
let newSessionClaudeAuthMode = 'subscription';
let newSessionClaudeAuthModeTouched = false;
let newSessionAgentCommands = {
  codex: 'codex',
  'claude-code': 'claude',
  kimi: 'kimi',
  pi: 'pi',
  agy: 'agy',
};
let newSessionCodexManagedContext = 'vanilla';
let newSessionCodexContextArchive = 'summary';
let newSessionCodexSandbox = '';
let newSessionCodexApprovalPolicy = '';
let newSessionCodexDefaultServiceTier = '';
let newSessionCodexFastMode = false;
let newSessionCodexFastModeTouched = false;
let newSessionCodexLaunchDefaultsLoaded = false;
// Keep an embedded offline catalog for a settings fetch that has not landed
// yet (or an older/unreachable daemon). A daemon-side parity test pins this
// JSON fallback to project::CODEX_MODEL_CATALOG; a successful settings fetch
// replaces it with the signed-in Codex account's cached catalog.
const NEW_SESSION_CODEX_MODEL_FALLBACK = Object.freeze(
/* codex-model-catalog:start */
[
  {"id":"gpt-5.6-sol","display_name":"GPT-5.6-Sol","default_reasoning_effort":"medium","reasoning_efforts":["low","medium","high","xhigh","max","ultra"]},
  {"id":"gpt-5.6-terra","display_name":"GPT-5.6-Terra","default_reasoning_effort":"medium","reasoning_efforts":["low","medium","high","xhigh","max","ultra"]},
  {"id":"gpt-5.6-luna","display_name":"GPT-5.6-Luna","default_reasoning_effort":"medium","reasoning_efforts":["low","medium","high","xhigh","max"]},
  {"id":"gpt-5.5","display_name":"GPT-5.5","default_reasoning_effort":"medium","reasoning_efforts":["low","medium","high","xhigh"]},
  {"id":"gpt-5.3-codex-spark","display_name":"GPT-5.3-Codex-Spark","default_reasoning_effort":"high","reasoning_efforts":["low","medium","high","xhigh"]},
  {"id":"gpt-5.4","display_name":"GPT-5.4","default_reasoning_effort":"medium","reasoning_efforts":["low","medium","high","xhigh"]},
  {"id":"gpt-5.4-mini","display_name":"GPT-5.4-Mini","default_reasoning_effort":"medium","reasoning_efforts":["low","medium","high","xhigh"]}
]
/* codex-model-catalog:end */
);
const NEW_SESSION_CODEX_REASONING_FALLBACK = Object.freeze(
/* codex-reasoning-efforts:start */
["none","minimal","low","medium","high","xhigh","max","ultra"]
/* codex-reasoning-efforts:end */
);
let newSessionCodexModelCatalog = NEW_SESSION_CODEX_MODEL_FALLBACK.map(entry => ({
  ...entry,
  reasoning_efforts: [...entry.reasoning_efforts],
}));
let newSessionCodexReasoningEfforts = [...NEW_SESSION_CODEX_REASONING_FALLBACK];
let newSessionCodexGlobalModel = '';
let newSessionCodexGlobalReasoningEffort = '';
let newSessionKimiGlobalModel = '';
let newSessionKimiGlobalThinking = '';
let newSessionKimiGlobalPermissionMode = 'manual';
let newSessionKimiGlobalPlanMode = false;
let newSessionKimiGlobalSwarmMode = false;
let newSessionKimiGlobalAllowedTools = null;
let newSessionAgyGlobalModel = '';
let newSessionPiGlobalModel = '';
let newSessionPiGlobalThinking = '';
let newSessionPiGlobalAllowedTools = null;
let newSessionSpawnPending = false;
let newSessionSpawnTask = '';
let newSessionSpawnName = '';
let newSessionSpawnTimeout = null;
let newSessionSpawnClearTimeout = null;
let newSessionSpawnRecent = null;
let newSessionSpawnRecentTimeout = null;
let sessionRenameEditing = null;
let sessionConfigEditing = null;
let sessionConfigSavePending = null;
let sessionDeletePending = null;
const NEW_SESSION_SPAWN_TIMEOUT_MS = 90000;
const NEW_SESSION_LAUNCH_FAILURE_GRACE_MS = 15000;

async function refreshControlPane() {
  // Deep links (#activity/control) route here during script evaluation,
  // before the dashboard transport is constructed — poll briefly instead
  // of throwing on a null transport and leaving the pane half-rendered.
  if (!dashboardTransport) {
    if (!refreshControlPane._waitingForTransport) {
      refreshControlPane._waitingForTransport = true;
      const retry = () => {
        if (dashboardTransport) {
          refreshControlPane._waitingForTransport = false;
          refreshControlPane();
        } else {
          setTimeout(retry, 250);
        }
      };
      setTimeout(retry, 250);
    }
    return;
  }
  try {
    const d = await fetchDashboardSettings();
    setClaudeAuthModeDefaults(d);
    controlCurrentBackend = normalizeAgentId(d.external_agent);
    controlCodexConfig = {
      command: d.codex_command || 'codex',
      managed_command: d.codex_managed_command || '',
      sandbox: normalizeCodexSandbox(d.codex_sandbox || 'workspace-write'),
      approval_policy: normalizeCodexApprovalPolicy(d.codex_approval_policy || 'on-request'),
      model: d.codex_model || '',
      reasoning_effort: d.codex_reasoning_effort || '',
      service_tier: normalizeCodexServiceTier(d.codex_service_tier || ''),
      web_search: !!d.codex_web_search,
      network_access: !!d.codex_network_access,
      writable_roots: Array.isArray(d.codex_writable_roots) ? d.codex_writable_roots : [],
      managed_context: d.codex_managed_context || 'vanilla',
      context_archive: d.codex_context_archive || 'summary',
    };
    newSessionCodexSandbox = controlCodexConfig.sandbox || 'workspace-write';
    newSessionCodexApprovalPolicy = controlCodexConfig.approval_policy || 'on-request';
    newSessionCodexDefaultServiceTier = controlCodexConfig.service_tier || '';
    newSessionCodexLaunchDefaultsLoaded = true;
    if (!newSessionCodexFastModeTouched) {
      newSessionCodexFastMode = codexServiceTierIsFast(newSessionCodexDefaultServiceTier);
    }
    controlClaudeConfig = {
      model: d.claude_model || '',
      effort: d.claude_effort || '',
      permission_mode: d.claude_permission_mode || 'default',
      allowed_tools: Array.isArray(d.claude_allowed_tools) ? d.claude_allowed_tools : [],
    };
    controlKimiConfig = {
      command: d.kimi_command || 'kimi',
      model: d.kimi_model || '',
      thinking: d.kimi_thinking || '',
      permission_mode: d.kimi_permission_mode || 'manual',
      plan_mode: !!d.kimi_plan_mode,
      swarm_mode: !!d.kimi_swarm_mode,
      allowed_tools: kimiAllowedToolsFromSettings(d),
    };
    controlPiConfig = {
      command: d.pi_command || 'pi',
      model: d.pi_model || '',
      thinking: d.pi_thinking || '',
      allowed_tools: Array.isArray(d.pi_allowed_tools)
        ? normalizeKimiToolNames(d.pi_allowed_tools)
        : null,
    };
    controlApprovalRules = {};
    for (const cat of CONTROL_APPROVAL_CATEGORIES) {
      const v = d['approval_' + cat];
      controlApprovalRules[cat] = (v === 'auto' || v === 'ask' || v === 'deny') ? v : 'ask';
    }
    renderControlPane();
  } catch (e) {
    console.warn('Failed to load control-pane config:', e);
  }
}

function renderControlPane() {
  const badge = document.getElementById('control-backend-badge');
  const codexSection = document.getElementById('control-codex-section');
  const claudeSection = document.getElementById('control-claude-section');
  const kimiSection = document.getElementById('control-kimi-section');
  const piSection = document.getElementById('control-pi-section');
  const agySection = document.getElementById('control-agy-section');
  const emptyMsg = document.getElementById('control-no-backend');
  const isCodex = controlCurrentBackend === 'codex';
  const isClaude = controlCurrentBackend === 'claude-code';
  const isKimi = controlCurrentBackend === 'kimi';
  const isPi = controlCurrentBackend === 'pi';
  const isAgy = controlCurrentBackend === 'agy';
  if (badge) badge.textContent = controlCurrentBackend || 'none';
  if (codexSection) codexSection.style.display = isCodex ? '' : 'none';
  if (claudeSection) claudeSection.style.display = isClaude ? '' : 'none';
  if (kimiSection) kimiSection.style.display = isKimi ? '' : 'none';
  if (piSection) piSection.style.display = isPi ? '' : 'none';
  if (agySection) agySection.style.display = isAgy ? '' : 'none';
  if (emptyMsg) emptyMsg.style.display = (isCodex || isClaude || isKimi || isPi || isAgy) ? 'none' : '';
  const $ = id => document.getElementById(id);
  if (isClaude) {
    const modelInp = $('control-claude-model');
    const effortSel = $('control-claude-effort');
    const modeSel = $('control-claude-permission-mode');
    const toolsTA = $('control-claude-allowed-tools');
    if (modelInp) modelInp.value = controlClaudeConfig.model || '';
    if (effortSel) effortSel.value = controlClaudeConfig.effort || '';
    if (modeSel) modeSel.value = controlClaudeConfig.permission_mode || 'default';
    if (toolsTA) toolsTA.value = (controlClaudeConfig.allowed_tools || []).join('\n');
  }
  if (isKimi) {
    const modelInp = $('control-kimi-model');
    const thinkingSel = $('control-kimi-thinking');
    const permissionSel = $('control-kimi-permission-mode');
    const planToggle = $('control-kimi-plan-mode');
    const swarmToggle = $('control-kimi-swarm-mode');
    if (modelInp) modelInp.value = controlKimiConfig.model || '';
    if (thinkingSel) thinkingSel.value = controlKimiConfig.thinking || '';
    if (permissionSel) permissionSel.value = controlKimiConfig.permission_mode || 'manual';
    if (planToggle) planToggle.checked = !!controlKimiConfig.plan_mode;
    if (swarmToggle) swarmToggle.checked = !!controlKimiConfig.swarm_mode;
    renderKimiToolsEditor(
      'control-kimi-tools-mode',
      'control-kimi-allowed-tools',
      controlKimiConfig.allowed_tools,
    );
  }
  if (isPi) {
    const modelInp = $('control-pi-model');
    const thinkingInp = $('control-pi-thinking');
    const toolsTA = $('control-pi-tools');
    if (modelInp) modelInp.value = controlPiConfig.model || '';
    if (thinkingInp) thinkingInp.value = controlPiConfig.thinking || '';
    if (toolsTA) {
      toolsTA.value = Array.isArray(controlPiConfig.allowed_tools)
        ? (controlPiConfig.allowed_tools.length
          ? controlPiConfig.allowed_tools.join('\n')
          : '(no tools)')
        : '';
    }
  }
  if (isCodex) {
    const sandboxSel = $('control-codex-sandbox');
    const approvalSel = $('control-codex-approval');
    const modelInp = $('control-codex-model');
    const reasoningSel = $('control-codex-reasoning');
    const serviceTierSel = $('control-codex-service-tier');
    const webSearch = $('control-codex-web-search');
    const webSearchStatus = $('control-codex-web-search-status');
    const managedContextSel = $('control-codex-managed-context');
    const contextArchiveSel = $('control-codex-context-archive');
    const networkCb = $('control-codex-network');
    const networkStatus = $('control-codex-network-status');
    const networkRow = $('control-codex-network-row');
    const networkHint = $('control-codex-network-hint');
    const rootsTA = $('control-codex-writable-roots');
    if (sandboxSel) sandboxSel.value = controlCodexConfig.sandbox;
    if (approvalSel) approvalSel.value = controlCodexConfig.approval_policy;
    if (modelInp) modelInp.value = controlCodexConfig.model || '';
    if (reasoningSel) reasoningSel.value = controlCodexConfig.reasoning_effort || '';
    if (serviceTierSel) serviceTierSel.value = normalizeCodexServiceTier(controlCodexConfig.service_tier || '');
    if (webSearch) webSearch.checked = !!controlCodexConfig.web_search;
    if (webSearchStatus) webSearchStatus.textContent = controlCodexConfig.web_search ? 'on' : 'off';
    if (managedContextSel) managedContextSel.value = controlCodexConfig.managed_context || 'vanilla';
    if (contextArchiveSel) contextArchiveSel.value = controlCodexConfig.context_archive || 'summary';
    if (networkCb) networkCb.checked = !!controlCodexConfig.network_access;
    if (networkStatus) networkStatus.textContent = controlCodexConfig.network_access ? 'on' : 'off';
    // Network access only matters inside workspace-write. Grey out + annotate
    // otherwise so the toggle doesn't look like it's silently doing nothing.
    const netApplies = controlCodexConfig.sandbox === 'workspace-write';
    if (networkCb) networkCb.disabled = !netApplies;
    if (networkRow) networkRow.style.opacity = netApplies ? '' : '0.55';
    if (networkHint) {
      networkHint.style.color = netApplies ? '' : 'var(--overlay0)';
    }
    if (rootsTA) rootsTA.value = (controlCodexConfig.writable_roots || []).join('\n');
  }
  // Approval rules apply to the internal agent regardless of external backend,
  // so they're rendered unconditionally.
  for (const cat of CONTROL_APPROVAL_CATEGORIES) {
    const sel = $('control-approval-' + cat);
    if (sel && controlApprovalRules[cat]) sel.value = controlApprovalRules[cat];
  }
  updateControlAppliesNote();
  // ui-v2: the Settings → Autonomy card renders the same rules — keep it
  // in step whenever this pane refreshes (inert without the flag).
  if (typeof ui2SettingsSyncFromControl === 'function') ui2SettingsSyncFromControl();
}

function updateControlAppliesNote() {
  const note = document.getElementById('control-applies-note');
  if (!note) return;
  if (controlBackendActive) {
    note.textContent = 'task running — changes apply on next task';
    note.classList.add('pending');
  } else {
    note.textContent = controlAppliesBaseText;
    note.classList.remove('pending');
  }
}

function dispatchControlMsg(payload) {
  payload = hostedControlNormalizeControlMessage(payload);
  if (!payload) {
    if (typeof showControlToast === 'function') {
      showControlToast('error', 'That action is outside this hosted lease preset');
    }
    return;
  }
  const action = String(payload?.action || '').trim();
  if (DASHBOARD_SESSION_CONTROL_MSG_RPC_ACTIONS.has(action)) {
    dispatchSessionControlMsg(payload);
    return;
  }
  if (DASHBOARD_ACTION_MSG_RPC_ACTIONS.has(action)) {
    dispatchDashboardActionMsg(payload);
    return;
  }
  // Transport F7: the RPC leg rides the daemonApi facade. api_control_msg
  // is WS-twin residue (no HTTP row exists by design — its HTTP-era twin
  // is the /ws intent stream below), so the facade can never take an HTTP
  // lane for it; the availability derivation replaces the hand-rolled
  // canUseRpc + status-boolean probe (the status boolean once landed, the
  // hello_ack features list before that — denied and too-old daemons fall
  // through to /ws exactly as the strict boolean did). A tunnel attempt is
  // final either way: never replayed over /ws (the hosted validators probe
  // exactly this).
  if (
    action &&
    DASHBOARD_CONTROL_MSG_RPC_ACTIONS.has(action) &&
    daemonApi.availability('api_control_msg').ok
  ) {
    daemonApi.request('api_control_msg', { message: payload }, { timeoutMs: 10000 })
      .then(resp => {
        if (resp.ok) return;
        // A delivered refusal (the daemon's action allowlist said no —
        // drift the SPA/daemon parity pins make near-impossible) is a
        // delivered response: surface it instead of the pre-facade silent
        // swallow, and still never replay it.
        console.warn(`[dashboard-control] ${action} ControlMsg RPC refused; not replaying over /ws`, resp.body?.error || resp.status);
        if (typeof showControlToast === 'function') {
          showControlToast('error', resp.body?.error || 'Dashboard control request failed');
        }
      })
      .catch(err => {
        console.warn(`[dashboard-control] ${action} ControlMsg RPC failed; not replaying over /ws`, err);
        if (typeof showControlToast === 'function') {
          showControlToast('error', err?.message || 'Dashboard control request failed');
        }
      });
    return;
  }
  if (dashboardConnectModeEnabled()) {
    dashboardConnectMutationUnavailable(action, 'Control request');
    return;
  }
  if (app && app.send_server_action) {
    // Refused-send contract (see dispatchSessionControlMsg): only an
    // explicit false means the frame never reached an open /ws.
    if (app.send_server_action(payload) === false) {
      if (typeof dashboardTriggerEventLaneFallback === 'function') {
        dashboardTriggerEventLaneFallback(`${action || 'control'} intent found no open event lane`);
      }
      console.warn('control pane: no open event lane, refused', action || payload);
      if (typeof showControlToast === 'function') {
        showControlToast('error', 'Dashboard control connection is down — reconnecting. Retry in a moment.');
      }
    }
  } else {
    console.warn('control pane: no app connection, dropped', payload);
  }
}

function onControlSandboxChange(ev) {
  const mode = ev.target.value;
  if (mode === controlCodexConfig.sandbox) return;
  controlCodexConfig.sandbox = mode;
  dispatchControlMsg({ action: 'set_codex_sandbox', mode });
}

function onControlApprovalChange(ev) {
  const policy = ev.target.value;
  if (policy === controlCodexConfig.approval_policy) return;
  controlCodexConfig.approval_policy = policy;
  dispatchControlMsg({ action: 'set_codex_approval_policy', policy });
}

function onControlApprovalRuleChange(ev) {
  const category = ev.target.dataset.approvalCategory;
  const rule = ev.target.value;
  if (!category) return;
  if (rule === controlApprovalRules[category]) return;
  controlApprovalRules[category] = rule;
  dispatchControlMsg({ action: 'set_approval_rule', category, rule });
}

function onControlModelCommit(ev) {
  const model = ev.target.value.trim();
  const current = (controlCodexConfig.model || '').trim();
  if (model === current) return;
  controlCodexConfig.model = model;
  dispatchControlMsg({ action: 'set_codex_model', model: model || null });
}

function onControlClaudeModelCommit(ev) {
  const model = ev.target.value.trim();
  const current = (controlClaudeConfig.model || '').trim();
  if (model === current) return;
  controlClaudeConfig.model = model;
  dispatchControlMsg({ action: 'set_claude_model', model: model || null });
}

function onControlClaudeEffortChange(ev) {
  const effort = ev.target.value;
  if (effort === (controlClaudeConfig.effort || '')) return;
  controlClaudeConfig.effort = effort;
  dispatchControlMsg({ action: 'set_claude_effort', effort: effort || null });
}

function onControlClaudePermissionModeChange(ev) {
  const mode = ev.target.value;
  if (mode === (controlClaudeConfig.permission_mode || 'default')) return;
  controlClaudeConfig.permission_mode = mode;
  dispatchControlMsg({ action: 'set_claude_permission_mode', mode });
}

function onControlClaudeAllowedToolsCommit(ev) {
  const tools = ev.target.value
    .split('\n')
    .map(t => t.trim())
    .filter(Boolean);
  const current = controlClaudeConfig.allowed_tools || [];
  if (tools.length === current.length && tools.every((t, i) => t === current[i])) return;
  controlClaudeConfig.allowed_tools = tools;
  dispatchControlMsg({ action: 'set_claude_allowed_tools', tools });
}

function onControlKimiModelCommit(ev) {
  const model = ev.target.value.trim();
  if (model === String(controlKimiConfig.model || '').trim()) return;
  controlKimiConfig.model = model;
  dispatchControlMsg({ action: 'set_kimi_model', model: model || null });
}

function onControlKimiThinkingChange(ev) {
  const thinking = ev.target.value || '';
  if (thinking === (controlKimiConfig.thinking || '')) return;
  controlKimiConfig.thinking = thinking;
  dispatchControlMsg({ action: 'set_kimi_thinking', thinking: thinking || null });
}

function onControlKimiPermissionModeChange(ev) {
  const mode = ev.target.value || 'manual';
  if (mode === (controlKimiConfig.permission_mode || 'manual')) return;
  controlKimiConfig.permission_mode = mode;
  dispatchControlMsg({ action: 'set_kimi_permission_mode', mode });
}

function onControlKimiPlanModeChange(ev) {
  const enabled = !!ev.target.checked;
  if (enabled === !!controlKimiConfig.plan_mode) return;
  controlKimiConfig.plan_mode = enabled;
  dispatchControlMsg({ action: 'set_kimi_plan_mode', enabled });
}

function onControlKimiSwarmModeChange(ev) {
  const enabled = !!ev.target.checked;
  if (enabled === !!controlKimiConfig.swarm_mode) return;
  controlKimiConfig.swarm_mode = enabled;
  dispatchControlMsg({ action: 'set_kimi_swarm_mode', enabled });
}

function onControlKimiAllowedToolsCommit(ev) {
  if (
    ev?.target?.id === 'control-kimi-tools-mode' &&
    ev.target.value === 'exact' &&
    normalizeKimiToolNames(
      document.getElementById('control-kimi-allowed-tools')?.value || '',
    ).length === 0
  ) {
    const input = document.getElementById('control-kimi-allowed-tools');
    if (input) {
      input.disabled = false;
      input.focus();
    }
    return;
  }
  const tools = readKimiToolsEditor(
    'control-kimi-tools-mode',
    'control-kimi-allowed-tools',
  );
  renderKimiToolsEditor(
    'control-kimi-tools-mode',
    'control-kimi-allowed-tools',
    tools,
  );
  if (sameKimiAllowedTools(tools, controlKimiConfig.allowed_tools)) return;
  controlKimiConfig.allowed_tools = tools;
  newSessionKimiGlobalAllowedTools = tools;
  dispatchControlMsg({ action: 'set_kimi_allowed_tools', tools });
}

function onControlReasoningChange(ev) {
  const effort = ev.target.value;
  if (effort === (controlCodexConfig.reasoning_effort || '')) return;
  controlCodexConfig.reasoning_effort = effort;
  dispatchControlMsg({ action: 'set_codex_reasoning_effort', effort: effort || null });
}

function onControlServiceTierChange(ev) {
  const serviceTier = normalizeCodexServiceTier(ev.target.value || '');
  if (serviceTier === normalizeCodexServiceTier(controlCodexConfig.service_tier || '')) return;
  controlCodexConfig.service_tier = serviceTier;
  newSessionCodexDefaultServiceTier = serviceTier;
  if (!newSessionCodexFastModeTouched) {
    newSessionCodexFastMode = codexServiceTierIsFast(serviceTier);
  }
  const settingsSel = document.getElementById('set-codex-service-tier');
  if (settingsSel) settingsSel.value = serviceTier;
  renderNewSessionAgentControls();
  dispatchControlMsg({ action: 'set_codex_service_tier', service_tier: serviceTier || null });
}

function onControlWebSearchChange(ev) {
  const enabled = ev.target.checked;
  controlCodexConfig.web_search = enabled;
  const s = document.getElementById('control-codex-web-search-status');
  if (s) s.textContent = enabled ? 'on' : 'off';
  dispatchControlMsg({ action: 'set_codex_web_search', enabled });
}

function onControlManagedContextChange(ev) {
  const mode = ev.target.value === 'managed' ? 'managed' : 'vanilla';
  if (mode === (controlCodexConfig.managed_context || 'vanilla')) return;
  controlCodexConfig.managed_context = mode;
  dispatchControlMsg({ action: 'set_codex_managed_context', mode });
}

function onControlContextArchiveChange(ev) {
  const mode = ['summary', 'exact', 'off'].includes(ev.target.value) ? ev.target.value : 'summary';
  if (mode === (controlCodexConfig.context_archive || 'summary')) return;
  controlCodexConfig.context_archive = mode;
  dispatchControlMsg({ action: 'set_codex_context_archive', mode });
}

function onControlNetworkChange(ev) {
  const enabled = ev.target.checked;
  controlCodexConfig.network_access = enabled;
  const s = document.getElementById('control-codex-network-status');
  if (s) s.textContent = enabled ? 'on' : 'off';
  dispatchControlMsg({ action: 'set_codex_network_access', enabled });
}

function onControlWritableRootsCommit(ev) {
  const raw = ev.target.value || '';
  const roots = raw
    .split('\n')
    .map(l => l.trim())
    .filter(l => l.length > 0);
  // Cheap dedupe-preserving-order so local state matches what the server will
  // normalize to; avoids a no-op reassign on the CodexConfigChanged reply.
  const deduped = [];
  for (const r of roots) if (!deduped.includes(r)) deduped.push(r);
  const current = controlCodexConfig.writable_roots || [];
  if (
    deduped.length === current.length &&
    deduped.every((v, i) => v === current[i])
  ) {
    return;
  }
  controlCodexConfig.writable_roots = deduped;
  dispatchControlMsg({ action: 'set_codex_writable_roots', roots: deduped });
}

// Apply a ClaudeConfigChanged event from the server — the Claude Code
// sibling of applyCodexConfigChanged below.
function applyClaudeConfigChanged(evt) {
  if (evt.model !== undefined && evt.model !== null) {
    controlClaudeConfig.model = evt.model;
  } else if (evt.model_cleared) {
    controlClaudeConfig.model = '';
  }
  if (evt.effort !== undefined && evt.effort !== null) {
    controlClaudeConfig.effort = evt.effort;
  } else if (evt.effort_cleared) {
    controlClaudeConfig.effort = '';
  }
  if (evt.permission_mode) {
    controlClaudeConfig.permission_mode = evt.permission_mode;
  }
  if (Array.isArray(evt.allowed_tools)) {
    controlClaudeConfig.allowed_tools = evt.allowed_tools;
  }
  if (controlCurrentBackend === 'claude-code') renderControlPane();
}

function applyKimiConfigChanged(evt) {
  if (evt.command) {
    controlKimiConfig.command = evt.command;
    newSessionAgentCommands.kimi = evt.command;
    const input = document.getElementById('set-kimi-command');
    if (input) input.value = evt.command;
  }
  if (evt.model !== undefined && evt.model !== null) {
    controlKimiConfig.model = evt.model;
    newSessionKimiGlobalModel = evt.model;
  } else if (evt.model_cleared) {
    controlKimiConfig.model = '';
    newSessionKimiGlobalModel = '';
  }
  if (evt.thinking !== undefined && evt.thinking !== null) {
    controlKimiConfig.thinking = evt.thinking;
    newSessionKimiGlobalThinking = evt.thinking;
  } else if (evt.thinking_cleared) {
    controlKimiConfig.thinking = '';
    newSessionKimiGlobalThinking = '';
  }
  if (evt.permission_mode) {
    controlKimiConfig.permission_mode = evt.permission_mode;
    newSessionKimiGlobalPermissionMode = evt.permission_mode;
  }
  if (typeof evt.plan_mode === 'boolean') {
    controlKimiConfig.plan_mode = evt.plan_mode;
    newSessionKimiGlobalPlanMode = evt.plan_mode;
  }
  if (typeof evt.swarm_mode === 'boolean') {
    controlKimiConfig.swarm_mode = evt.swarm_mode;
    newSessionKimiGlobalSwarmMode = evt.swarm_mode;
  }
  if (Array.isArray(evt.allowed_tools)) {
    controlKimiConfig.allowed_tools = normalizeKimiToolNames(evt.allowed_tools);
    newSessionKimiGlobalAllowedTools = controlKimiConfig.allowed_tools;
  } else if (evt.allowed_tools_cleared) {
    controlKimiConfig.allowed_tools = null;
    newSessionKimiGlobalAllowedTools = null;
  }
  renderNewSessionAgentControls();
  if (controlCurrentBackend === 'kimi') renderControlPane();
}

// Apply a CodexConfigChanged event from the server, keeping the pane in
// sync with toggles from other browsers (and our own server-confirmed write).
function applyCodexConfigChanged(evt) {
  if (evt.command) {
    controlCodexConfig.command = evt.command;
    newSessionAgentCommands.codex = evt.command;
    const input = document.getElementById('set-codex-command');
    if (input) input.value = evt.command;
    renderNewSessionAgentControls();
  }
  if (evt.managed_command !== undefined && evt.managed_command !== null) {
    controlCodexConfig.managed_command = evt.managed_command;
  } else if (evt.managed_command_cleared) {
    controlCodexConfig.managed_command = '';
  }
  if (evt.managed_command !== undefined || evt.managed_command_cleared) {
    const input = document.getElementById('set-codex-managed-command');
    if (input) input.value = controlCodexConfig.managed_command || '';
  }
  // Keep the per-launch defaults in lockstep: stationStartSession / the
  // New Session pane send these as explicit per-session overrides, so a
  // stale value here silently defeats a just-changed global policy (the
  // managed_context/context_archive arms below already did this).
  if (evt.sandbox) {
    controlCodexConfig.sandbox = evt.sandbox;
    newSessionCodexSandbox = normalizeCodexSandbox(evt.sandbox) || newSessionCodexSandbox;
  }
  if (evt.approval_policy) {
    controlCodexConfig.approval_policy = evt.approval_policy;
    newSessionCodexApprovalPolicy =
      normalizeCodexApprovalPolicy(evt.approval_policy) || newSessionCodexApprovalPolicy;
  }
  if (evt.model !== undefined && evt.model !== null) {
    controlCodexConfig.model = evt.model;
  } else if (evt.model_cleared) {
    controlCodexConfig.model = '';
  }
  if (evt.reasoning_effort !== undefined && evt.reasoning_effort !== null) {
    controlCodexConfig.reasoning_effort = evt.reasoning_effort;
  } else if (evt.reasoning_effort_cleared) {
    controlCodexConfig.reasoning_effort = '';
  }
  if (evt.service_tier !== undefined && evt.service_tier !== null) {
    controlCodexConfig.service_tier = normalizeCodexServiceTier(evt.service_tier);
  } else if (evt.service_tier_cleared) {
    controlCodexConfig.service_tier = '';
  }
  if (evt.service_tier !== undefined || evt.service_tier_cleared) {
    const tier = normalizeCodexServiceTier(controlCodexConfig.service_tier || '');
    newSessionCodexDefaultServiceTier = tier;
    if (!newSessionCodexFastModeTouched) {
      newSessionCodexFastMode = codexServiceTierIsFast(tier);
    }
    const settingsSel = document.getElementById('set-codex-service-tier');
    if (settingsSel) settingsSel.value = tier;
    renderNewSessionAgentControls();
  }
  if (typeof evt.web_search === 'boolean') controlCodexConfig.web_search = evt.web_search;
  if (typeof evt.network_access === 'boolean') controlCodexConfig.network_access = evt.network_access;
  if (Array.isArray(evt.writable_roots)) controlCodexConfig.writable_roots = evt.writable_roots;
  if (evt.managed_context) {
    controlCodexConfig.managed_context = evt.managed_context;
    newSessionCodexManagedContext = evt.managed_context === 'managed' ? 'managed' : 'vanilla';
    renderNewSessionAgentControls();
  }
  if (evt.context_archive) {
    controlCodexConfig.context_archive = evt.context_archive;
    newSessionCodexContextArchive = normalizeContextArchiveMode(evt.context_archive);
    renderNewSessionAgentControls();
  }
  // Sandbox change may flip the network-access row's enabled state — full
  // re-render is the simplest way to keep disabled-styling in sync.
  renderControlPane();
}

// Track in-flight action dispatches so the UI can grey buttons out until a
// matching CodexThreadActionResult arrives (or a short timeout elapses).
const controlPendingActions = new Map(); // op -> { timeoutHandle, btnEl }
const DETACHED_CODEX_ACTION_ATTACH_NOTICE_MS = 15000;
const DETACHED_CODEX_ACTION_ATTACH_TIMEOUT_MS = 120000;
const pendingDetachedCodexThreadActions = new Map(); // session id -> [{ op, params, noticeHandle, timeoutHandle }]

function sessionIdsForPendingDetachedActions(sessionId) {
  return relatedSessionIdsForSession(sessionId);
}

function relatedSessionIdsForSession(sessionId) {
  const sid = String(sessionId || '').trim();
  const ids = new Set();
  if (sid) ids.add(sid);
  for (const [id, meta] of sessionMetadataById) {
    if (!id || !meta) continue;
    if (
      meta.backendSessionId === sid ||
      meta.intendantSessionId === sid
    ) {
      ids.add(id);
    }
  }
  return ids;
}

function queueDetachedCodexThreadAction(sessionId, op, params = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) return false;
  const resume = detachedSessionResumeMessage(sid, '', true, []);
  const source = normalizeAgentId(resume?.source);
  if (!resume || !source) {
    showControlToast('error', `/${op} failed: external session is not attached`);
    return false;
  }
  const label = prettyAgentName(source) || 'external agent';
  const item = { op, params: params || {}, noticeHandle: 0, timeoutHandle: 0 };
  item.noticeHandle = setTimeout(() => {
    const queue = pendingDetachedCodexThreadActions.get(sid) || [];
    if (queue.includes(item)) {
      showControlToast('info', `Still attaching ${label} session before /${op}`);
    }
  }, DETACHED_CODEX_ACTION_ATTACH_NOTICE_MS);
  item.timeoutHandle = setTimeout(() => {
    const queue = pendingDetachedCodexThreadActions.get(sid) || [];
    const next = queue.filter(entry => entry !== item);
    if (next.length > 0) pendingDetachedCodexThreadActions.set(sid, next);
    else pendingDetachedCodexThreadActions.delete(sid);
    clearTimeout(item.noticeHandle);
    showControlToast('error', `/${op} failed: ${label} session did not attach`);
  }, DETACHED_CODEX_ACTION_ATTACH_TIMEOUT_MS);
  const queue = pendingDetachedCodexThreadActions.get(sid) || [];
  const shouldRequestAttach = queue.length === 0;
  queue.push(item);
  pendingDetachedCodexThreadActions.set(sid, queue);
  if (shouldRequestAttach) dispatchControlMsg(resume);
  stationUpsertCodexThreadActionActivity(op, sid, 'attaching');
  showControlToast('info', `Attaching ${label} session before /${op}`);
  return true;
}

function canAttachSessionWindow(sessionId, win = null) {
  const sid = String(sessionId || '').trim();
  if (!sid) return false;
  if (sessionWindowIsSide(sid) || sessionWindowIsSubagent(sid)) return false;
  const source = externalSourceForSessionWindow(sid, win);
  return !!source && source !== 'intendant' && sessionWindowIsDetached(sid);
}

function canQueueDetachedCodexThreadAction(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid || !canAttachSessionWindow(sid)) return false;
  const resume = detachedSessionResumeMessage(sid, '', true, []);
  return !!resume && !!normalizeAgentId(resume.source);
}

function flushPendingDetachedCodexThreadActions(sessionId) {
  const ids = sessionIdsForPendingDetachedActions(sessionId);
  for (const sid of ids) {
    const queue = pendingDetachedCodexThreadActions.get(sid);
    if (!queue || queue.length === 0) continue;
    pendingDetachedCodexThreadActions.delete(sid);
    for (const item of queue) {
      clearTimeout(item.noticeHandle);
      clearTimeout(item.timeoutHandle);
      dispatchCodexThreadAction(item.op, item.params, sid, { skipDetachedAttach: true });
    }
  }
}

function dispatchCodexThreadAction(op, params, sessionId = '', options = {}) {
  const sid = String(sessionId || '').trim() || resolvePromptTargetSessionId();
  const normalizedOp = String(op || '').trim().toLowerCase().replace(/_/g, '-');
  if (!sid) {
    showControlToast('error', `/${op} needs a target session`);
    return false;
  }
  const actionState = options.internalSideClose && normalizedOp === 'side-close'
    ? { allowed: true, reason: '' }
    : (sid ? codexThreadActionStateForSession(sid, op) : { allowed: true, reason: '' });
  if (sid && !actionState.allowed) {
    showControlToast('error', `/${op} is not available here: ${actionState.reason}`);
    return false;
  }
  if (
    sid &&
    sessionWindowIsSide(sid) &&
    normalizedOp === 'undo' &&
    isSessionWindowEffectivelyActive(sid, currentPhase)
  ) {
    showControlToast('error', '/undo is available after the /side turn finishes or is stopped');
    return false;
  }
  if (sid && !options.skipDetachedAttach && sessionWindowIsDetached(sid)) {
    return queueDetachedCodexThreadAction(sid, op, params || {});
  }
  // Canonical backend-neutral action name; the server also accepts the
  // legacy `codex_thread_action` alias from older frontends.
  const payload = { action: 'thread_action', op, params: params || {} };
  if (sid) payload.session_id = sid;
  dispatchControlMsg(payload);
  stationUpsertCodexThreadActionActivity(op, sid, 'requested', '', { renderLog: false });
  return true;
}

function showControlToast(kind, text) {
  const controlBody = document.querySelector('#activity-control-pane .control-pane-body');
  const host = controlBody && controlBody.offsetParent !== null ? controlBody : document.body;
  if (!host) return;
  const existing = host.querySelector('.control-toast');
  if (existing) existing.remove();
  const toast = document.createElement('div');
  const toastKind = kind === 'error' ? 'error' : (kind === 'success' ? 'success' : 'info');
  toast.className = 'control-toast ' + toastKind;
  if (host === document.body) toast.classList.add('global-command-toast');
  toast.setAttribute('role', toastKind === 'error' ? 'alert' : 'status');
  toast.textContent = text;
  host.appendChild(toast);
  setTimeout(() => {
    if (toast.parentNode) toast.remove();
  }, 4500);
}

function unquoteSlashValue(value) {
  const s = String(value || '').trim();
  if (s.length >= 2) {
    const first = s[0];
    const last = s[s.length - 1];
    if ((first === '"' && last === '"') || (first === "'" && last === "'")) {
      return s.slice(1, -1).trim();
    }
  }
  return s;
}

function takeGoalNumberOption(text, names) {
  for (const name of names) {
    const re = new RegExp(`(?:^|\\s)--${name}(?:=|\\s+)(\\S+)(?=\\s|$)`, 'i');
    const match = text.match(re);
    if (match) {
      const raw = match[1];
      const value = /^\d+$/.test(raw) ? Number(raw) : Number.NaN;
      const nextText = (text.slice(0, match.index) + ' ' + text.slice(match.index + match[0].length)).replace(/\s+/g, ' ').trim();
      return { found: true, value, text: nextText };
    }
  }
  return { found: false, value: null, text };
}

function takeGoalFlag(text, names) {
  for (const name of names) {
    const re = new RegExp(`(?:^|\\s)--${name}(?=\\s|$)`, 'i');
    const match = text.match(re);
    if (match) {
      const nextText = (text.slice(0, match.index) + ' ' + text.slice(match.index + match[0].length)).replace(/\s+/g, ' ').trim();
      return { found: true, text: nextText };
    }
  }
  return { found: false, text };
}

function takeGoalStringOption(text, names) {
  for (const name of names) {
    const re = new RegExp(`(?:^|\\s)--${name}(?:=|\\s+)(\\S+)(?=\\s|$)`, 'i');
    const match = text.match(re);
    if (match) {
      const nextText = (text.slice(0, match.index) + ' ' + text.slice(match.index + match[0].length)).replace(/\s+/g, ' ').trim();
      return { found: true, value: match[1], text: nextText };
    }
  }
  return { found: false, value: null, text };
}

function parseGoalSlash(rest) {
  let text = String(rest || '').trim();
  if (!text) return { op: 'goal', params: {} };

  const exact = text.toLowerCase();
  const exactOps = {
    clear: 'goal-clear',
    reset: 'goal-clear',
    pause: 'goal-pause',
    paused: 'goal-pause',
    resume: 'goal-resume',
    active: 'goal-resume',
    edit: 'goal-edit',
    complete: 'goal-complete',
    completed: 'goal-complete',
    done: 'goal-complete',
    'budget-limited': 'goal-budget-limited',
    budget_limited: 'goal-budget-limited',
    status: 'goal',
    show: 'goal',
    get: 'goal',
  };
  if (exactOps[exact]) return { op: exactOps[exact], params: {} };

  const params = {};
  let op = 'goal';

  const clear = takeGoalFlag(text, ['clear']);
  if (clear.found) {
    return { op: 'goal-clear', params: {} };
  }
  text = clear.text;

  for (const [flag, action] of [
    ['pause', 'goal-pause'],
    ['resume', 'goal-resume'],
    ['complete', 'goal-complete'],
    ['budget-limited', 'goal-budget-limited'],
  ]) {
    const taken = takeGoalFlag(text, [flag]);
    if (taken.found) {
      op = action;
      text = taken.text;
      break;
    }
  }

  const status = takeGoalStringOption(text, ['status']);
  if (status.found) {
    params.status = status.value;
    text = status.text;
  }

  const budget = takeGoalNumberOption(text, ['budget', 'token-budget', 'tokens']);
  if (budget.found) {
    if (!Number.isSafeInteger(budget.value) || budget.value <= 0) {
      return { error: '/goal failed: token budget must be a positive integer' };
    }
    params.tokenBudget = budget.value;
    text = budget.text;
  }

  const turnBudget = takeGoalNumberOption(text, ['turn-budget', 'turns']);
  if (turnBudget.found) {
    if (!Number.isSafeInteger(turnBudget.value) || turnBudget.value <= 0) {
      return { error: '/goal failed: turn budget must be a positive integer' };
    }
    params.turnBudget = turnBudget.value;
    text = turnBudget.text;
  }

  const wallClockBudgetMs = takeGoalNumberOption(
    text,
    ['wall-clock-budget-ms', 'wall-clock-ms', 'wall-ms']
  );
  if (wallClockBudgetMs.found) {
    if (!Number.isSafeInteger(wallClockBudgetMs.value) || wallClockBudgetMs.value <= 0) {
      return { error: '/goal failed: wall-clock budget milliseconds must be a positive integer' };
    }
    params.wallClockBudgetMs = wallClockBudgetMs.value;
    text = wallClockBudgetMs.text;
  }

  const wallClockBudgetSeconds = takeGoalNumberOption(
    text,
    ['wall-clock-budget', 'wall-clock-budget-seconds', 'wall-clock-seconds', 'wall-seconds']
  );
  if (wallClockBudgetSeconds.found) {
    if (!Number.isSafeInteger(wallClockBudgetSeconds.value) || wallClockBudgetSeconds.value <= 0) {
      return { error: '/goal failed: wall-clock budget seconds must be a positive integer' };
    }
    if (wallClockBudgetMs.found) {
      return { error: '/goal failed: provide wall-clock budget in milliseconds or seconds, not both' };
    }
    params.wallClockBudgetSeconds = wallClockBudgetSeconds.value;
    text = wallClockBudgetSeconds.text;
  }

  const clearBudget = takeGoalFlag(text, ['clear-budget', 'no-budget']);
  if (clearBudget.found) {
    params.tokenBudget = null;
    text = clearBudget.text;
  }

  const objective = unquoteSlashValue(text);
  if (objective) {
    if ([...objective].length > 4000) {
      return { error: '/goal failed: objective must be 4000 characters or fewer' };
    }
    params.objective = objective;
  }

  return { op, params };
}

function parseCodexSlashCommand(text) {
  const trimmed = String(text || '').trim();
  if (!trimmed.startsWith('/')) return null;
  const match = trimmed.match(/^\/([A-Za-z][\w-]*)(?:\s+([\s\S]*))?$/);
  if (!match) return null;
  const name = match[1].toLowerCase();
  const rest = (match[2] || '').trim();
  if (name === 'fork') {
    const params = {};
    const forkName = unquoteSlashValue(rest);
    if (forkName) params.name = forkName;
    return { op: 'fork', params };
  }
  if (name === 'side' || name === 'btw') {
    const params = {};
    const prompt = unquoteSlashValue(rest);
    if (prompt) params.prompt = prompt;
    return { op: 'side', params };
  }
  if (name === 'fast') {
    if (rest) return { error: '/fast does not accept arguments' };
    return { op: 'fast', params: {} };
  }
  if (
    name === 'rewind-anchor' ||
    name === 'rewind-to-item' ||
    name === 'rollback-anchor' ||
    name === 'rollback-to-item'
  ) {
    const tokens = rest.split(/\s+/).map(s => s.trim()).filter(Boolean);
    if (tokens.length === 0) {
      return { error: `/${name} requires an item id` };
    }
    let position = 'after';
    const last = tokens[tokens.length - 1].toLowerCase();
    if (last === 'before' || last === 'after') {
      position = last;
      tokens.pop();
    }
    const itemId = unquoteSlashValue(tokens.join(' '));
    if (!itemId) return { error: `/${name} requires an item id` };
    return { op: 'rewind-anchor', params: { itemId, position } };
  }
  if (
    name === 'rewind-backout' ||
    name === 'rewind-inspect' ||
    name === 'context-rewind-backout'
  ) {
    const cacheReset = takeGoalFlag(rest, ['allow-cache-reset', 'allow-cache-breaking-fork']);
    const recordId = unquoteSlashValue(cacheReset.text);
    if (!recordId) return { error: `/${name} requires a rewind record id` };
    const params = { recordId, mode: 'inspect' };
    if (cacheReset.found) params.allowCacheReset = true;
    return { op: 'rewind-backout', params };
  }
  if (
    name === 'rewind-restore' ||
    name === 'context-rewind-restore'
  ) {
    const cacheReset = takeGoalFlag(rest, ['allow-cache-reset', 'allow-cache-breaking-fork']);
    const recordId = unquoteSlashValue(cacheReset.text);
    if (!recordId) return { error: `/${name} requires a rewind record id` };
    const params = { recordId, mode: 'restore' };
    if (cacheReset.found) params.allowCacheReset = true;
    return { op: 'rewind-backout', params };
  }
  if (name === 'rewind') {
    const tokens = rest.split(/\s+/).map(s => s.trim()).filter(Boolean);
    const mode = (tokens.shift() || '').toLowerCase();
    if (mode !== 'inspect' && mode !== 'backout' && mode !== 'fork' && mode !== 'restore') return null;
    const cacheReset = takeGoalFlag(tokens.join(' '), ['allow-cache-reset', 'allow-cache-breaking-fork']);
    const recordId = unquoteSlashValue(cacheReset.text);
    if (!recordId) return { error: `/rewind ${mode} requires a rewind record id` };
    const params = { recordId, mode: mode === 'backout' ? 'inspect' : mode };
    if (cacheReset.found) params.allowCacheReset = true;
    return { op: 'rewind-backout', params };
  }
  if (name === 'goal') return parseGoalSlash(rest);
  return null;
}

function dispatchCodexSlashCommand(parsed) {
  if (!parsed || parsed.error) {
    showControlToast('error', parsed?.error || 'Slash command failed');
    return false;
  }
  const sid = resolvePromptTargetSessionId();
  if (!sid) {
    if (parsed.op === 'fast') {
      dispatchControlMsg({ action: 'create_session', task: '/fast', agent: 'codex' });
      showControlToast('info', 'Starting a fast Codex session');
      return true;
    }
    showControlToast('error', `/${parsed.op}: select a target session first`);
    return false;
  }
  if (parsed.op === 'goal-edit') {
    const spec = codexThreadActionSpec('goal-edit');
    runCodexThreadActionFromUi('goal-edit', spec || {}, sid);
    return true;
  }
  if (dispatchCodexThreadAction(parsed.op, parsed.params || {}, sid)) {
    markActionPending(parsed.op, sid);
    return true;
  }
  return false;
}

function markActionPending(op, sessionId = '') {
  const normalizedOp = String(op || '').trim().toLowerCase().replace(/_/g, '-');
  if (!normalizedOp) return;
  releaseActionPending(normalizedOp);
  const btns = Array.from(document.querySelectorAll(
    `.control-action-btn[data-codex-action="${normalizedOp}"]`
  )).filter(el => el.offsetParent !== null);
  btns.forEach(btn => btn.classList.add('pending'));
  // Safety: if no result arrives, release the button ourselves but keep a
  // visible Activity row so the action does not silently disappear.
  const timeoutHandle = setTimeout(() => {
    controlPendingActions.delete(normalizedOp);
    btns.forEach(btn => btn.classList.remove('pending'));
    if (sessionId) stationUpsertCodexThreadActionActivity(normalizedOp, sessionId, 'timeout');
  }, 60000);
  controlPendingActions.set(normalizedOp, { timeoutHandle, btnEls: btns, sessionId });
}

function releaseActionPending(op) {
  const normalizedOp = String(op || '').trim().toLowerCase().replace(/_/g, '-');
  const entry = controlPendingActions.get(normalizedOp);
  if (!entry) return;
  clearTimeout(entry.timeoutHandle);
  // `btnEls` is the new field (plural, set by markActionPending); fall back
  // to `btnEl` for any stale in-flight entry from older builds.
  if (Array.isArray(entry.btnEls)) {
    entry.btnEls.forEach(btn => btn.classList.remove('pending'));
  } else if (entry.btnEl) {
    entry.btnEl.classList.remove('pending');
  }
  controlPendingActions.delete(normalizedOp);
}

function parseGoalElapsedText(text) {
  const raw = String(text || '').trim();
  if (!raw) return null;
  const match = raw.match(/(?:(\d+)d\s*)?(?:(\d+)h\s*)?(?:(\d+)m\s*)?(?:(\d+)s\s*)?$/i);
  if (!match || !match[0].trim()) return null;
  const days = parseInt(match[1] || '0', 10);
  const hours = parseInt(match[2] || '0', 10);
  const minutes = parseInt(match[3] || '0', 10);
  const seconds = parseInt(match[4] || '0', 10);
  return (((days * 24 + hours) * 60 + minutes) * 60) + seconds;
}

function goalFromCodexActionResult(evt = {}) {
  if (!evt.success || !String(evt.action || '').startsWith('goal')) return undefined;
  const message = String(evt.message || '').trim();
  if (/^(goal cleared|no goal to clear|no goal set)$/i.test(message)) return null;
  const match = message.match(/^(?:goal updated|current goal):\s+([\s\S]+)$/i);
  if (!match) return undefined;
  const body = match[1].trim();
  const detailsMatch = body.match(/^([\s\S]*)\s+\(([\s\S]*)\)$/);
  const objective = (detailsMatch ? detailsMatch[1] : body).trim();
  if (!objective) return undefined;
  const details = detailsMatch ? detailsMatch[2] : '';
  const status = details.match(/(?:^|,\s*)status\s+([^,]+)/i)?.[1]?.trim();
  const elapsedText = details.match(/(?:^|,\s*)elapsed\s+([^,]+)/i)?.[1]?.trim();
  return normalizeSessionGoal({
    objective,
    status: status || 'active',
    elapsedSeconds: parseGoalElapsedText(elapsedText),
  });
}

function codexFastModeFromActionResult(evt = {}) {
  const action = String(evt.action || '').trim().toLowerCase().replace(/_/g, '-');
  if (action !== 'fast' || evt.success !== true) return null;
  const message = String(evt.message || '').toLowerCase();
  if (/\benabled\b/.test(message)) return true;
  if (/\bdisabled\b/.test(message)) return false;
  return null;
}

function handleCodexThreadActionResult(evt) {
  releaseActionPending(evt.action);
  const goal = goalFromCodexActionResult(evt);
  const goalSessionId = evt.session_id || evt.sessionId;
  stationUpsertCodexThreadActionActivity(
    evt.action,
    goalSessionId,
    evt.success ? 'ok' : 'failed',
    evt.message
  );
  if (goal !== undefined && goalSessionId) {
    applySessionGoal({ session_id: goalSessionId, goal });
  }
  const fastMode = codexFastModeFromActionResult(evt);
  if (fastMode !== null && goalSessionId) {
    applyCodexFastModeToSession(goalSessionId, fastMode);
  }
  let successText = `/${evt.action}: ${evt.message}`;
  if (evt.success && evt.action === 'rename') {
    const sid = String(evt.session_id || '').trim();
    const rename = String(evt.message || '').match(
      /^(Codex thread|Claude Code session|Kimi session|Pi session) renamed to\s+(.+)$/i
    );
    const name = String(rename?.[2] || '').trim();
    const source = /^Pi session$/i.test(rename?.[1] || '')
      ? 'pi'
      : /^Kimi session$/i.test(rename?.[1] || '')
        ? 'kimi'
        : /^Claude Code session$/i.test(rename?.[1] || '')
          ? 'claude-code'
          : 'codex';
    if (sid && name) {
      applySessionRenameToUi(sid, source, name);
      updateSessionWindow(sid, { name });
      successText = `Renamed session to ${name}`;
    }
    refreshSessionWindowMetadata(600);
    scheduleSessionsMetadataRefresh(200);
    closeSessionRenameModalIfMatches(sid);
  } else if (!evt.success && evt.action === 'rename') {
    showSessionRenameStatus(`Rename session failed: ${evt.message}`, 'error', evt.session_id);
  }
  showControlToast(
    evt.success ? 'success' : 'error',
    evt.success
      ? successText
      : `/${evt.action} failed: ${evt.message}`
  );
}

function handleCodexThreadActionRequested(evt) {
  const action = String(evt.action || '').trim().toLowerCase().replace(/_/g, '-');
  const sid = String(evt.session_id || evt.sessionId || '').trim();
  if (!action) return;
  markActionPending(action, sid);
  stationUpsertCodexThreadActionActivity(action, sid, 'requested');
}

function normalizeUserMessageEditStatus(status) {
  const s = String(status || '').trim().toLowerCase().replace(/_/g, '-');
  if (s === 'success' || s === 'succeeded' || s === 'applied') return 'ok';
  if (s === 'error' || s === 'failure') return 'failed';
  if (['requested', 'attaching', 'queued', 'running', 'ok', 'failed'].includes(s)) return s;
  return 'requested';
}

function userMessageEditStatusIsTerminal(status) {
  return status === 'ok' || status === 'failed';
}

function handleUserMessageEditStatus(evt = {}) {
  const sid = String(evt.session_id || evt.sessionId || '').trim();
  const turn = Number(evt.user_turn_index ?? evt.userTurnIndex ?? 0);
  const status = normalizeUserMessageEditStatus(evt.status);
  const message = String(evt.message || evt.reason || '').trim();
  if (!sid && (!Number.isInteger(turn) || turn <= 0)) return;

  stationUpsertUserMessageEditActivity(sid, turn, status, message, {
    // submitEditedUserMessage renders the local "requested" row immediately.
    renderLog: status !== 'requested',
  });

  if (sid && !processingLogReplay) {
    if (userMessageEditStatusIsTerminal(status)) {
      clearSessionWindowPendingActive(sid, 'idle');
    } else {
      markSessionWindowPendingActive(sid);
    }
  }
  if (status === 'failed') {
    const detail = compactSessionText(message || 'edit failed');
    showControlToast('error', detail.toLowerCase().startsWith('edit failed') ? detail : `Edit failed: ${detail}`);
  }
}

function handleUserMessageRewind(evt = {}) {
  const sid = String(evt.session_id || evt.sessionId || '').trim();
  const turn = Number(evt.user_turn_index ?? evt.userTurnIndex ?? 0);
  const turnsRemoved = Number(evt.turns_removed ?? evt.turnsRemoved ?? 0);
  if (sid && Number.isInteger(turn) && turn > 0) {
    if (!applyThreadHistoryChangeSet(evt)) {
      markActivityContextRewind(sid, turn, turnsRemoved);
    }
    stationUpsertUserMessageEditActivity(
      sid,
      turn,
      'ok',
      turnsRemoved > 0
        ? `rewound ${turnsRemoved} turn${turnsRemoved === 1 ? '' : 's'}`
        : 'rewound existing context',
      { renderLog: false }
    );
  }
}

function handleSessionRenameResult(evt) {
  const sid = String(evt.session_id || '').trim();
  if (evt.success) {
    const name = compactSessionText(evt.name);
    if (sid && name) applySessionRenameToUi(sid, evt.source || '', name);
    refreshSessionWindowMetadata(600);
    scheduleSessionsMetadataRefresh(200);
    closeSessionRenameModalIfMatches(sid);
  } else {
    showSessionRenameStatus(`Rename session failed: ${evt.message}`, 'error', sid);
  }
  stationScheduleUpdate();
  showControlToast(
    evt.success ? 'success' : 'error',
    evt.success ? evt.message : `Rename session failed: ${evt.message}`
  );
}

function currentGoalForSessionAction(sessionId) {
  const sid = String(sessionId || '').trim();
  for (const id of relatedSessionIdsForSession(sid)) {
    const meta = sessionMetadataById.get(id) || {};
    const goal = normalizeSessionGoal(meta.goal || meta.session_goal || meta.sessionGoal || null);
    if (goal) return goal;
  }
  return null;
}

function sessionTargetUsesKimiGoalBudgets(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return false;
  for (const id of relatedSessionIdsForSession(sid)) {
    if (externalSourceForSessionWindow(id) === 'kimi') return true;
    const actions = sessionThreadActionOps(id);
    if (
      Array.isArray(actions) &&
      actions.includes('thinking') &&
      actions.includes('models') &&
      actions.includes('tools-set')
    ) {
      return true;
    }
  }
  return false;
}

function parsePositiveGoalBudgetInput(value) {
  const raw = String(value || '').trim();
  if (!/^\d+$/.test(raw)) return null;
  const parsed = Number(raw);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null;
}

async function promptOptionalGoalBudget({
  title,
  label,
  submitLabel,
  errorLabel,
}) {
  const raw = await showDashboardPrompt({
    title,
    label,
    placeholder: 'Optional',
    multiline: false,
    submitLabel,
  });
  if (raw === null) return { ok: false, value: null };
  if (!raw.trim()) return { ok: true, value: null };
  const value = parsePositiveGoalBudgetInput(raw);
  if (value === null) {
    showControlToast('error', `/goal failed: ${errorLabel} must be a positive integer`);
    return { ok: false, value: null };
  }
  return { ok: true, value };
}

async function promptCodexThreadActionParams(opts = {}) {
  let params = {};
  if (opts.promptName) {
    const name = await showDashboardPrompt({
      title: 'Fork thread',
      label: 'Fork name',
      placeholder: 'Leave empty for auto',
      multiline: false,
    });
    if (name === null) return null;
    if (name.trim()) params.name = name.trim();
  } else if (opts.promptSide) {
    const prompt = await showDashboardPrompt({
      title: 'Start side thread',
      label: 'Side prompt',
      rows: 5,
      submitLabel: 'Start side',
    });
    if (prompt === null) return null;
    if (!prompt.trim()) {
      showControlToast('error', '/side failed: prompt is required');
      return null;
    }
    params.prompt = prompt.trim();
  } else if (opts.promptReview) {
    const prompt = await showDashboardPrompt({
      title: 'Review prompt',
      label: 'Prompt',
      placeholder: 'Leave empty to review current changes with backend defaults',
      rows: 5,
      submitLabel: 'Review',
    });
    if (prompt === null) return null;
    if (prompt.trim()) params.prompt = prompt.trim();
  } else if (opts.promptTools) {
    const tools = await showDashboardPrompt({
      title: 'Set active tools',
      label: 'Exact tool names',
      placeholder: 'Comma- or newline-separated; leave empty to disable all tools',
      rows: 5,
      submitLabel: 'Continue',
    });
    if (tools === null) return null;
    params.names = Array.from(new Set(
      tools
        .split(/[\n,]/)
        .map(name => name.trim())
        .filter(Boolean)
    ));
  } else if (opts.promptRename) {
    const name = await showDashboardPrompt({
      title: 'Rename thread',
      label: opts.promptRenameLabel || 'Thread name',
      multiline: false,
      submitLabel: 'Rename',
    });
    if (name === null) return null;
    if (!name.trim()) {
      showControlToast('error', '/rename failed: thread name is required');
      return null;
    }
    params.name = name.trim();
  } else if (opts.promptGoal) {
    const objective = await showDashboardPrompt({
      title: 'Set goal',
      label: 'Goal objective',
      rows: 5,
      maxLength: 4000,
      submitLabel: 'Continue',
    });
    if (objective === null) return null;
    if (!objective.trim()) {
      showControlToast('error', '/goal failed: objective is required');
      return null;
    }
    if ([...objective.trim()].length > 4000) {
      showControlToast('error', '/goal failed: objective must be 4000 characters or fewer');
      return null;
    }
    params.objective = objective.trim();
    const kimiBudgets = sessionTargetUsesKimiGoalBudgets(opts.sessionId);
    const tokenBudget = await promptOptionalGoalBudget({
      title: 'Set token budget',
      label: 'Token budget',
      submitLabel: kimiBudgets ? 'Continue' : 'Set goal',
      errorLabel: 'token budget',
    });
    if (!tokenBudget.ok) return null;
    if (tokenBudget.value !== null) params.tokenBudget = tokenBudget.value;
    if (kimiBudgets) {
      const turnBudget = await promptOptionalGoalBudget({
        title: 'Set Kimi turn budget',
        label: 'Turn budget',
        submitLabel: 'Continue',
        errorLabel: 'turn budget',
      });
      if (!turnBudget.ok) return null;
      if (turnBudget.value !== null) params.turnBudget = turnBudget.value;

      const wallClockBudget = await promptOptionalGoalBudget({
        title: 'Set Kimi wall-clock budget',
        label: 'Wall-clock budget (seconds)',
        submitLabel: 'Set goal',
        errorLabel: 'wall-clock budget seconds',
      });
      if (!wallClockBudget.ok) return null;
      if (wallClockBudget.value !== null) {
        params.wallClockBudgetSeconds = wallClockBudget.value;
      }
    }
  } else if (opts.promptGoalEdit) {
    const goal = currentGoalForSessionAction(opts.sessionId);
    if (!goal?.objective) {
      showControlToast('error', '/goal edit failed: no goal is currently set');
      return null;
    }
    const objective = await showDashboardPrompt({
      title: 'Edit goal',
      label: 'Goal objective',
      rows: 5,
      maxLength: 4000,
      submitLabel: 'Update goal',
      initialValue: goal.objective,
    });
    if (objective === null) return null;
    if (!objective.trim()) {
      showControlToast('error', '/goal edit failed: objective is required');
      return null;
    }
    if ([...objective.trim()].length > 4000) {
      showControlToast('error', '/goal edit failed: objective must be 4000 characters or fewer');
      return null;
    }
    params.objective = objective.trim();
    if (goal.status === 'budget-limited' || goal.status === 'complete') {
      params.status = 'active';
    }
  } else if (opts.turns) {
    const n = parseInt(opts.turns, 10);
    if (!isNaN(n) && n > 0) params.turns = n;
  }
  if (opts.confirm) {
    const ok = await showDashboardConfirm({
      title: opts.confirmTitle || 'Confirm thread action',
      message: opts.confirm,
      confirmLabel: opts.confirmLabel || 'Continue',
    });
    if (!ok) return null;
  }
  return params;
}

async function onControlActionBtnClick(ev) {
  const btn = ev.currentTarget;
  if (btn.classList.contains('pending') || btn.disabled) return;
  const op = btn.dataset.codexAction;
  if (!op) return;
  const spec = codexThreadActionSpec(op);
  if (!spec) {
    showControlToast('error', `Unknown thread action /${op}`);
    return;
  }
  await runCodexThreadActionFromUi(op, spec);
}

async function runCodexThreadActionFromUi(op, opts = {}, sessionId = '') {
  const sid = String(sessionId || '').trim() || resolvePromptTargetSessionId();
  const params = await promptCodexThreadActionParams({
    promptName: opts.promptName,
    promptSide: opts.promptSide,
    promptReview: opts.promptReview,
    promptTools: opts.promptTools,
    promptRename: opts.promptRename,
    promptGoal: opts.promptGoal,
    promptGoalEdit: opts.promptGoalEdit,
    sessionId: sid,
    turns: opts.turns,
    confirm: opts.confirm,
    confirmTitle: opts.confirmTitle,
    confirmLabel: opts.confirmLabel,
  });
  if (params === null) return;
  // Init is a task dispatch, not an RPC: send as a regular task instead so
  // the agent loop picks it up and AGENTS.md flows through the normal
  // approval path. The backend dispatcher also accepts /init and will
  // return an error if it doesn't recognise it.
  if (op === 'init') {
    const task = 'Create or update AGENTS.md at the project root with a concise project description, directory structure, important commands, and coding conventions. Base it on the existing repository files.';
    if (dispatchSessionControlMsg({ action: 'start_task', task, direct: true })) {
      showControlToast('success', '/init: dispatched AGENTS.md task');
    }
    return;
  }
  const dispatchOp = opts.dispatchOp || op;
  if (dispatchCodexThreadAction(dispatchOp, params, sid)) {
    markActionPending(dispatchOp, sid);
  }
}

function wireControlPaneListeners() {
  const $ = id => document.getElementById(id);
  const sandboxSel = $('control-codex-sandbox');
  const approvalSel = $('control-codex-approval');
  const modelInp = $('control-codex-model');
  const reasoningSel = $('control-codex-reasoning');
  const serviceTierSel = $('control-codex-service-tier');
  const webSearch = $('control-codex-web-search');
  const managedContextSel = $('control-codex-managed-context');
  const contextArchiveSel = $('control-codex-context-archive');
  const networkCb = $('control-codex-network');
  const rootsTA = $('control-codex-writable-roots');
  if (sandboxSel) sandboxSel.addEventListener('change', onControlSandboxChange);
  if (approvalSel) approvalSel.addEventListener('change', onControlApprovalChange);
  if (reasoningSel) reasoningSel.addEventListener('change', onControlReasoningChange);
  if (serviceTierSel) serviceTierSel.addEventListener('change', onControlServiceTierChange);
  if (webSearch) webSearch.addEventListener('change', onControlWebSearchChange);
  if (managedContextSel) managedContextSel.addEventListener('change', onControlManagedContextChange);
  if (contextArchiveSel) contextArchiveSel.addEventListener('change', onControlContextArchiveChange);
  if (networkCb) networkCb.addEventListener('change', onControlNetworkChange);
  // Commit text inputs on blur or Enter so every keystroke doesn't ping the server.
  if (modelInp) {
    modelInp.addEventListener('change', onControlModelCommit);
    modelInp.addEventListener('blur', onControlModelCommit);
    modelInp.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        onControlModelCommit(ev);
      }
    });
  }
  if (rootsTA) {
    rootsTA.addEventListener('change', onControlWritableRootsCommit);
    rootsTA.addEventListener('blur', onControlWritableRootsCommit);
    // Commit on Ctrl/Cmd+Enter; plain Enter is newline (textarea).
    rootsTA.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter' && (ev.ctrlKey || ev.metaKey)) {
        ev.preventDefault();
        onControlWritableRootsCommit(ev);
      }
    });
  }
  document.querySelectorAll('.control-action-btn[data-codex-action]').forEach(btn => {
    btn.addEventListener('click', onControlActionBtnClick);
  });

  // ── Claude Code section ──
  const claudeModelInp = $('control-claude-model');
  const claudeEffortSel = $('control-claude-effort');
  const claudeModeSel = $('control-claude-permission-mode');
  const claudeToolsTA = $('control-claude-allowed-tools');
  if (claudeEffortSel) claudeEffortSel.addEventListener('change', onControlClaudeEffortChange);
  if (claudeModeSel) claudeModeSel.addEventListener('change', onControlClaudePermissionModeChange);
  if (claudeModelInp) {
    claudeModelInp.addEventListener('change', onControlClaudeModelCommit);
    claudeModelInp.addEventListener('blur', onControlClaudeModelCommit);
    claudeModelInp.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        onControlClaudeModelCommit(ev);
      }
    });
  }
  if (claudeToolsTA) {
    claudeToolsTA.addEventListener('change', onControlClaudeAllowedToolsCommit);
    claudeToolsTA.addEventListener('blur', onControlClaudeAllowedToolsCommit);
    claudeToolsTA.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter' && (ev.ctrlKey || ev.metaKey)) {
        ev.preventDefault();
        onControlClaudeAllowedToolsCommit(ev);
      }
    });
  }

  // ── Kimi Code section ──
  const kimiModelInp = $('control-kimi-model');
  const kimiThinkingSel = $('control-kimi-thinking');
  const kimiPermissionSel = $('control-kimi-permission-mode');
  const kimiPlanToggle = $('control-kimi-plan-mode');
  const kimiSwarmToggle = $('control-kimi-swarm-mode');
  const kimiToolsModeSelect = $('control-kimi-tools-mode');
  const kimiToolsInput = $('control-kimi-allowed-tools');
  if (kimiThinkingSel) kimiThinkingSel.addEventListener('change', onControlKimiThinkingChange);
  if (kimiPermissionSel) kimiPermissionSel.addEventListener('change', onControlKimiPermissionModeChange);
  if (kimiPlanToggle) kimiPlanToggle.addEventListener('change', onControlKimiPlanModeChange);
  if (kimiSwarmToggle) kimiSwarmToggle.addEventListener('change', onControlKimiSwarmModeChange);
  if (kimiToolsModeSelect) {
    kimiToolsModeSelect.addEventListener('change', onControlKimiAllowedToolsCommit);
  }
  if (kimiToolsInput) {
    kimiToolsInput.addEventListener('change', onControlKimiAllowedToolsCommit);
    kimiToolsInput.addEventListener('blur', onControlKimiAllowedToolsCommit);
    kimiToolsInput.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter' && (ev.ctrlKey || ev.metaKey)) {
        ev.preventDefault();
        onControlKimiAllowedToolsCommit();
      }
    });
  }
  if (kimiModelInp) {
    kimiModelInp.addEventListener('change', onControlKimiModelCommit);
    kimiModelInp.addEventListener('blur', onControlKimiModelCommit);
    kimiModelInp.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        onControlKimiModelCommit(ev);
      }
    });
  }

  // ── Approval-rule listeners (internal-agent autonomy gates) ──
  document.querySelectorAll('select[data-approval-category]').forEach(sel => {
    sel.addEventListener('change', onControlApprovalRuleChange);
  });
}

// Wire up once at DOM ready. switchActivitySubtab('control') will
// refreshControlPane() to populate values on first open.
if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', wireControlPaneListeners);
} else {
  wireControlPaneListeners();
}

// ── Shared session cache, diff renderer, and session-window helpers ──
let sessionsLoaded = false;
let _cachedSessions = [];
let sessionsMetadataRefreshTimer = null;

function formatContextTimestamp(ts) {
  if (!ts) return '--';
  const date = new Date(ts);
  if (Number.isNaN(date.getTime())) return String(ts);
  return date.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' });
}

const DIFF_LANGUAGE_EXTENSIONS = {
  js: 'javascript',
  jsx: 'javascript',
  mjs: 'javascript',
  cjs: 'javascript',
  ts: 'typescript',
  tsx: 'typescript',
  rs: 'rust',
  py: 'python',
  rb: 'ruby',
  go: 'go',
  java: 'java',
  c: 'c',
  h: 'c',
  cc: 'cpp',
  cpp: 'cpp',
  cxx: 'cpp',
  hpp: 'cpp',
  cs: 'csharp',
  swift: 'swift',
  kt: 'kotlin',
  kts: 'kotlin',
  php: 'php',
  sh: 'shell',
  bash: 'shell',
  zsh: 'shell',
  fish: 'shell',
  ps1: 'shell',
  json: 'json',
  jsonl: 'json',
  toml: 'toml',
  yaml: 'yaml',
  yml: 'yaml',
  md: 'markdown',
  markdown: 'markdown',
  css: 'css',
  scss: 'css',
  sass: 'css',
  html: 'html',
  htm: 'html',
  xml: 'xml',
  sql: 'sql',
};

const DIFF_LANGUAGE_LABELS = {
  javascript: 'JS',
  typescript: 'TS',
  rust: 'Rust',
  python: 'Python',
  ruby: 'Ruby',
  go: 'Go',
  java: 'Java',
  c: 'C',
  cpp: 'C++',
  csharp: 'C#',
  swift: 'Swift',
  kotlin: 'Kotlin',
  php: 'PHP',
  shell: 'Shell',
  json: 'JSON',
  toml: 'TOML',
  yaml: 'YAML',
  markdown: 'Markdown',
  css: 'CSS',
  html: 'HTML',
  xml: 'XML',
  sql: 'SQL',
};

const DIFF_COMMON_KEYWORDS = new Set([
  'as', 'async', 'await', 'break', 'case', 'catch', 'class', 'const',
  'continue', 'default', 'defer', 'delete', 'do', 'else', 'enum', 'export',
  'extends', 'false', 'finally', 'for', 'from', 'func', 'function', 'if',
  'import', 'in', 'interface', 'let', 'match', 'mod', 'mut', 'new', 'nil',
  'null', 'pub', 'return', 'self', 'static', 'struct', 'switch', 'this',
  'throw', 'trait', 'true', 'try', 'type', 'undefined', 'use', 'var', 'where',
  'while',
]);

function detectDiffLanguage(path) {
  const clean = String(path || '').split('?')[0].split('#')[0].toLowerCase();
  const base = clean.split(/[\\/]/).pop() || '';
  if (base === 'makefile' || base === 'dockerfile') return 'shell';
  if (base === 'cargo.toml') return 'toml';
  if (base === 'package.json' || base === 'tsconfig.json') return 'json';
  const m = base.match(/\.([a-z0-9]+)$/);
  return m ? (DIFF_LANGUAGE_EXTENSIONS[m[1]] || '') : '';
}

function diffLanguageLabel(language) {
  return DIFF_LANGUAGE_LABELS[language] || '';
}

function spanSyntax(cls, value) {
  return `<span class="${cls}">${escapeHtml(value)}</span>`;
}

function highlightMarkdownFragment(src) {
  let html = escapeHtml(src);
  html = html.replace(/^(\s{0,3}#{1,6})(\s.*)?$/, '<span class="syntax-md-heading">$1</span>$2');
  html = html.replace(/^(\s*(?:[-*+]|\d+\.|&gt;))(\s+)/, '<span class="syntax-md-marker">$1</span>$2');
  html = html.replace(/(`[^`]+`)/g, '<span class="syntax-md-code">$1</span>');
  html = html.replace(/(\*\*[^*]+\*\*)/g, '<span class="syntax-keyword">$1</span>');
  return html;
}

function highlightJsonLikeFragment(src) {
  let html = escapeHtml(src);
  html = html.replace(/(&quot;(?:\\.|[^&])*?&quot;)(\s*:)/g, '<span class="output-json-key">$1</span>$2');
  html = html.replace(/(:\s*)(&quot;(?:\\.|[^&])*?&quot;)/g, '$1<span class="syntax-string">$2</span>');
  html = html.replace(/\b(true|false|null)\b/g, '<span class="syntax-keyword">$1</span>');
  html = html.replace(/\b(-?\d+(?:\.\d+)?)\b/g, '<span class="syntax-number">$1</span>');
  return html;
}

function highlightProgrammingFragment(src, language) {
  let html = '';
  let i = 0;
  const hashComment = ['python', 'ruby', 'shell', 'toml', 'yaml'].includes(language);
  const sqlComment = language === 'sql';

  while (i < src.length) {
    const ch = src[i];
    const next = src[i + 1] || '';

    if (hashComment && ch === '#') {
      html += spanSyntax('syntax-comment', src.slice(i));
      break;
    }
    if (sqlComment && ch === '-' && next === '-') {
      html += spanSyntax('syntax-comment', src.slice(i));
      break;
    }
    if (ch === '/' && next === '/') {
      html += spanSyntax('syntax-comment', src.slice(i));
      break;
    }
    if (ch === '/' && next === '*') {
      const end = src.indexOf('*/', i + 2);
      const stop = end === -1 ? src.length : end + 2;
      html += spanSyntax('syntax-comment', src.slice(i, stop));
      i = stop;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === '`') {
      const quote = ch;
      let j = i + 1;
      while (j < src.length) {
        if (src[j] === '\\') { j += 2; continue; }
        if (src[j] === quote) { j++; break; }
        j++;
      }
      html += spanSyntax('syntax-string', src.slice(i, j));
      i = j;
      continue;
    }
    if (/[0-9]/.test(ch) && (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1] || ''))) {
      let j = i + 1;
      while (j < src.length && /[A-Za-z0-9_.]/.test(src[j])) j++;
      html += spanSyntax('syntax-number', src.slice(i, j));
      i = j;
      continue;
    }
    if (/[A-Za-z_$]/.test(ch)) {
      let j = i + 1;
      while (j < src.length && /[A-Za-z0-9_$]/.test(src[j])) j++;
      const token = src.slice(i, j);
      const rest = src.slice(j).trimStart();
      if (DIFF_COMMON_KEYWORDS.has(token)) {
        html += spanSyntax('syntax-keyword', token);
      } else if (/^[A-Z][A-Za-z0-9_$]*$/.test(token)) {
        html += spanSyntax('syntax-type', token);
      } else if (rest.startsWith('(')) {
        html += spanSyntax('syntax-fn', token);
      } else {
        html += escapeHtml(token);
      }
      i = j;
      continue;
    }
    if ('{}[]().,;:'.includes(ch)) {
      html += spanSyntax('syntax-punct', ch);
    } else {
      html += escapeHtml(ch);
    }
    i++;
  }
  return html;
}

function highlightDiffCodeFragment(src, language) {
  if (!language) return escapeHtml(src);
  if (language === 'markdown') return highlightMarkdownFragment(src);
  if (language === 'json') return highlightJsonLikeFragment(src);
  return highlightProgrammingFragment(src, language);
}

function renderDiffLineCode(line, cls, language) {
  if (!language || cls.includes('diff-line-file') || cls.includes('diff-line-hunk')) {
    return escapeHtml(line);
  }
  if (line.startsWith('+') || line.startsWith('-') || line.startsWith(' ')) {
    return escapeHtml(line[0]) + highlightDiffCodeFragment(line.slice(1), language);
  }
  return highlightDiffCodeFragment(line, language);
}

function renderDiffLines(diffText, path = '') {
  if (!diffText) return '<span class="changes-empty">No changes</span>';
  let oldLine = null;
  let newLine = null;
  const language = detectDiffLanguage(path);
  const lines = diffText.endsWith('\n') ? diffText.slice(0, -1).split('\n') : diffText.split('\n');
  return lines.map(line => {
    let cls = 'diff-line diff-line-ctx';
    let oldNo = '';
    let newNo = '';

    if (line.startsWith('@@')) {
      cls = 'diff-line diff-line-hunk';
      const m = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
      if (m) {
        oldLine = Number(m[1]);
        newLine = Number(m[2]);
      }
    } else if (line.startsWith('+++') || line.startsWith('---') || line.startsWith('diff --git')) {
      cls = 'diff-line diff-line-file';
    } else if (line.startsWith('+')) {
      cls = 'diff-line diff-line-add';
      if (newLine !== null) newNo = String(newLine++);
    } else if (line.startsWith('-')) {
      cls = 'diff-line diff-line-del';
      if (oldLine !== null) oldNo = String(oldLine++);
    } else {
      if (oldLine !== null) oldNo = String(oldLine++);
      if (newLine !== null) newNo = String(newLine++);
    }

    return `<span class="${cls}"><span class="diff-old">${oldNo}</span><span class="diff-new">${newNo}</span><span class="diff-code">${renderDiffLineCode(line, cls, language)}</span></span>`;
  }).join('');
}

function normalizeDiffPath(raw) {
  const path = String(raw || '').split('\t')[0].trim();
  if (!path || path === '/dev/null') return '';
  return path
    .replace(/^"|"$/g, '')
    .replace(/^(a|b)\//, '');
}

function parseDiffMetadataLine(line) {
  const m = String(line || '').match(/^# intendant-(project-root|cwd):\s*(.*)$/);
  if (!m) return null;
  const key = m[1] === 'project-root' ? 'projectRoot' : 'cwd';
  return { key, value: m[2].trim() };
}

function parseDiffGitLine(line) {
  const match = String(line || '').match(/^diff --git\s+(.+?)\s+(.+)$/);
  if (!match) return { oldPath: '', newPath: '' };
  return {
    oldPath: normalizeDiffPath(match[1]),
    newPath: normalizeDiffPath(match[2]),
  };
}

function createParsedDiffFile(oldPath = '', newPath = '') {
  return {
    oldPath,
    newPath,
    path: newPath || oldPath || 'diff',
    lines: [],
    added: 0,
    removed: 0,
    seenOldHeader: false,
    seenNewHeader: false,
  };
}

function parseUnifiedDiff(diffText) {
  const text = String(diffText || '');
  const files = [];
  const metadata = {};
  let current = null;
  const lines = text.endsWith('\n') ? text.slice(0, -1).split('\n') : text.split('\n');
  const pushFile = (oldPath = '', newPath = '') => {
    current = createParsedDiffFile(oldPath, newPath);
    files.push(current);
    return current;
  };
  const ensureFile = () => current || pushFile();

  for (const line of lines) {
    const meta = parseDiffMetadataLine(line);
    if (meta) {
      metadata[meta.key] = meta.value;
      continue;
    }
    if (line.startsWith('diff --git ')) {
      const parsed = parseDiffGitLine(line);
      pushFile(parsed.oldPath, parsed.newPath).lines.push(line);
      continue;
    }
    if (line.startsWith('--- ')) {
      if (!current || current.seenOldHeader || current.lines.some(l => l.startsWith('@@'))) {
        pushFile();
      }
      current.oldPath = normalizeDiffPath(line.slice(4));
      current.path = current.newPath || current.oldPath || current.path;
      current.seenOldHeader = true;
      current.lines.push(line);
      continue;
    }
    if (line.startsWith('+++ ')) {
      ensureFile();
      current.newPath = normalizeDiffPath(line.slice(4));
      current.path = current.newPath || current.oldPath || current.path;
      current.seenNewHeader = true;
      current.lines.push(line);
      continue;
    }

    ensureFile().lines.push(line);
    if (line.startsWith('+')) current.added += 1;
    else if (line.startsWith('-')) current.removed += 1;
  }

  const visibleFiles = files.filter(file => file.lines.length > 0);
  const totalAdded = visibleFiles.reduce((sum, file) => sum + file.added, 0);
  const totalRemoved = visibleFiles.reduce((sum, file) => sum + file.removed, 0);
  return {
    files: visibleFiles,
    added: totalAdded,
    removed: totalRemoved,
    projectRoot: metadata.projectRoot || '',
    cwd: metadata.cwd || '',
  };
}

function diffLogContent(c) {
  const content = String(c?.content || '');
  const source = String(c?.source || '').toLowerCase();
  if (source === 'diff') return content;
  if (!content.startsWith('External agent diff')) return content;
  const firstLineEnd = content.indexOf('\n');
  return firstLineEnd >= 0 ? content.slice(firstLineEnd + 1) : '';
}

function isDiffLog(c) {
  const content = String(c?.content || '');
  const source = String(c?.source || '').toLowerCase();
  if (source === 'diff') return true;
  if (!content.startsWith('External agent diff')) return false;
  const diffText = diffLogContent(c);
  return /(^|\n)(diff --git |--- |\+\+\+ |@@ )/.test(diffText);
}

function diffLogSummaryHtml(parsed) {
  const files = parsed.files || [];
  const fileCount = files.length;
  const displayFileCount = fileCount || 1;
  const fileLabel = `${displayFileCount} file${displayFileCount === 1 ? '' : 's'}`;
  const paths = files
    .map(file => file.path)
    .filter(Boolean);
  const pathText = paths.length > 3
    ? `${paths.slice(0, 3).join(', ')} +${paths.length - 3} more`
    : paths.join(', ');
  const stats = `<span class="diff-log-summary-add">+${parsed.added || 0}</span> <span class="diff-log-summary-del">-${parsed.removed || 0}</span>`;
  return `<span class="status-dot"></span><span class="diff-log-summary-main">diff &middot; ${escapeHtml(fileLabel)} &middot; ${stats}</span>`
    + (pathText ? `<span class="diff-log-summary-paths" title="${escapeHtml(paths.join(', '))}">${escapeHtml(pathText)}</span>` : '');
}

function isAbsolutePath(path) {
  const value = String(path || '');
  return value.startsWith('/') || /^[A-Za-z]:[\\/]/.test(value);
}

function joinPathForDisplay(root, path) {
  const base = String(root || '').replace(/[\\/]+$/, '');
  const rel = String(path || '').replace(/^[\\/]+/, '');
  if (!base || !rel) return '';
  const sep = /^[A-Za-z]:[\\/]/.test(base) ? '\\' : '/';
  return `${base}${sep}${rel}`;
}

function projectRootForDiff(parsed, options = {}) {
  if (parsed?.projectRoot) return parsed.projectRoot;
  if (options.projectRoot) return options.projectRoot;
  const sid = String(options.sessionId || '').trim();
  if (sid) {
    const meta = sessionMetadataById.get(sid) || {};
    if (meta.projectRoot) return meta.projectRoot;
    if (meta.cwd) return meta.cwd;
  }
  return '';
}

function absolutePathForDiffFile(file, parsed, options = {}) {
  const path = file.path || file.newPath || file.oldPath || '';
  if (!path) return '';
  if (isAbsolutePath(path)) return path;
  const root = projectRootForDiff(parsed, options);
  return root ? joinPathForDisplay(root, path) : '';
}

function diffFileHeaderInfo(file) {
  const lines = file.lines || [];
  const renameFrom = lines.find(line => line.startsWith('rename from '))?.slice('rename from '.length).trim() || '';
  const renameTo = lines.find(line => line.startsWith('rename to '))?.slice('rename to '.length).trim() || '';
  const hasNewFileMode = lines.some(line => line.startsWith('new file mode '));
  const hasDeletedFileMode = lines.some(line => line.startsWith('deleted file mode '));
  let status = 'modified';
  if (renameFrom || renameTo) {
    status = 'renamed';
  } else if (hasNewFileMode || (!file.oldPath && !!file.newPath)) {
    status = 'new';
  } else if (hasDeletedFileMode || (!!file.oldPath && !file.newPath)) {
    status = 'deleted';
  }
  return { status, renameFrom, renameTo };
}

function diffStatusLabel(status) {
  return {
    new: 'new file',
    deleted: 'deleted',
    renamed: 'renamed',
    modified: 'modified',
  }[status] || 'modified';
}

function isUnifiedDiffFileHeaderLine(line) {
  return line.startsWith('diff --git ')
    || line.startsWith('index ')
    || line.startsWith('new file mode ')
    || line.startsWith('deleted file mode ')
    || line.startsWith('old mode ')
    || line.startsWith('new mode ')
    || line.startsWith('similarity index ')
    || line.startsWith('dissimilarity index ')
    || line.startsWith('rename from ')
    || line.startsWith('rename to ')
    || line.startsWith('copy from ')
    || line.startsWith('copy to ')
    || line.startsWith('--- ')
    || line.startsWith('+++ ');
}

function renderDiffLogLines(file) {
  const visibleLines = (file.lines || []).filter(line => !isUnifiedDiffFileHeaderLine(line));
  return renderDiffLines(visibleLines.join('\n'), file.path || file.newPath || file.oldPath || '');
}

function appendDiffBadge(container, text, className = '') {
  if (!text) return;
  const badge = document.createElement('span');
  badge.className = `diff-log-file-badge${className ? ` ${className}` : ''}`;
  badge.textContent = text;
  container.appendChild(badge);
}

function absolutePathForDiffPath(path, parsed, options = {}) {
  const value = String(path || '').trim();
  if (!value) return '';
  if (isAbsolutePath(value)) return value;
  const root = projectRootForDiff(parsed, options);
  return root ? joinPathForDisplay(root, value) : value;
}

function renderDiffLogBody(body, parsed, options = {}) {
  body.innerHTML = '';
  const files = parsed.files && parsed.files.length ? parsed.files : [createParsedDiffFile('', '')];
  for (const file of files) {
    const fileEl = document.createElement('div');
    fileEl.className = 'diff-log-file';

    const header = document.createElement('div');
    header.className = 'diff-log-file-header';
    const pathWrap = document.createElement('span');
    pathWrap.className = 'diff-log-file-path-wrap';
    const mainRow = document.createElement('span');
    mainRow.className = 'diff-log-file-main-row';
    const path = document.createElement('span');
    path.className = 'diff-log-file-path';
    const absolutePath = absolutePathForDiffFile(file, parsed, options);
    path.textContent = absolutePath || file.path || 'diff';
    path.title = absolutePath || [file.oldPath, file.newPath].filter(Boolean).join(' -> ') || file.path || 'diff';
    mainRow.appendChild(path);

    const badges = document.createElement('span');
    badges.className = 'diff-log-file-badges';
    const language = detectDiffLanguage(file.path || file.newPath || file.oldPath || '');
    const languageLabel = diffLanguageLabel(language);
    const headerInfo = diffFileHeaderInfo(file);
    appendDiffBadge(badges, languageLabel, 'lang');
    appendDiffBadge(badges, diffStatusLabel(headerInfo.status), `status ${headerInfo.status}`);
    appendDiffBadge(badges, `+${file.added || 0}`, 'add');
    appendDiffBadge(badges, `-${file.removed || 0}`, 'del');
    mainRow.appendChild(badges);
    pathWrap.appendChild(mainRow);

    if (headerInfo.status === 'renamed' && headerInfo.renameFrom) {
      const detailRow = document.createElement('span');
      detailRow.className = 'diff-log-file-detail-row';
      const label = document.createElement('span');
      label.className = 'diff-log-file-detail-label';
      label.textContent = 'Renamed from';
      const oldPath = document.createElement('span');
      oldPath.className = 'diff-log-file-abs-path';
      const oldAbsolutePath = absolutePathForDiffPath(headerInfo.renameFrom, parsed, options);
      oldPath.textContent = oldAbsolutePath;
      oldPath.title = oldAbsolutePath;
      detailRow.appendChild(label);
      detailRow.appendChild(oldPath);
      pathWrap.appendChild(detailRow);
    }

    header.appendChild(pathWrap);
    fileEl.appendChild(header);

    const lines = document.createElement('pre');
    lines.className = 'diff-log-lines';
    lines.innerHTML = renderDiffLogLines(file);
    fileEl.appendChild(lines);
    body.appendChild(fileEl);
  }
}

function resetSessionWindowLog(win) {
  if (!win || !win.log) return;
  win.logHistory = [];
  win.renderStart = 0;
  win.renderEnd = 0;
  if (typeof renderSessionWindowLogPlaceholder === 'function') {
    renderSessionWindowLogPlaceholder(win);
  } else {
    win.log.innerHTML = '<div class="session-window-empty">Waiting for events...</div>';
  }
  win.followOutput = true;
  updateSessionWindowJumpButton(win);
  scheduleSessionWindowGridFit();
}

function resetSessionWindowsForReplay(entries) {
  const ids = new Set();
  for (const entry of entries || []) {
    const sid = entry && entry.session_id;
    if (sid) ids.add(sessionWindowTargetForLogSession(sid));
  }
  for (const sid of ids) {
    const win = sessionWindows.get(sid);
    if (win) resetSessionWindowLog(win);
  }
}

function clearLogs(options = {}) {
  const clearSessionWindows = options.clearSessionWindows !== false;
  clearMainLogContainers();
  logEntryCount = 0;
  updateLogEmptyState();
  activeCommandOutputGroups.clear();
  commandOutputGroups.clear();
  // The main feed's reasoning-dedupe registry tracks what the feed SHOWS
  // — emptied feed, emptied registry (41b-reasoning-log.js), or a
  // reconnect replay's rows would be skipped as already-rendered.
  resetLiveFeedReasoningDedupe();
  if (clearSessionWindows) {
    for (const win of sessionWindows.values()) {
      resetSessionWindowLog(win);
    }
  }
}

function renderTurnSeparator(turn) {
  finalizeActiveCommandOutputGroup();
  const stream = currentMainLogContainer();
  if (!stream) return;
  const sep = document.createElement('div');
  sep.className = 'log-turn-sep';
  sep.textContent = '\u2500\u2500 Turn ' + turn + ' \u2500\u2500';
  stream.appendChild(sep);
}

// Stores base64 image data keyed by DOM element — lazy-loaded on expand
const _logImageStore = new WeakMap();
const _deferredCommandOutputStore = new WeakMap();
const _lazyCommandOutputStore = new WeakMap();
const _wiredCollapsibleLogEntries = new WeakSet();
const _wiredCommandOutputLogEntries = new WeakSet();
const _wiredDiffLogEntries = new WeakSet();

function appendDeferredLogImages(entry, cnt) {
  if (!entry || !cnt || !_logImageStore.has(entry)) return;
  const imgs = _logImageStore.get(entry);
  _logImageStore.delete(entry);
  const gallery = document.createElement('div');
  gallery.className = 'log-image-gallery';
  for (const b64 of imgs) {
    const img = document.createElement('img');
    img.src = 'data:image/png;base64,' + b64;
    img.className = 'log-screenshot';
    img.loading = 'lazy';
    gallery.appendChild(img);
  }
  cnt.appendChild(gallery);
}

function wireCollapsibleLogEntry(entry, cnt, sourceEntry = null) {
  if (!entry || !cnt || _wiredCollapsibleLogEntries.has(entry)) return;
  if (sourceEntry && _logImageStore.has(sourceEntry) && !_logImageStore.has(entry)) {
    _logImageStore.set(entry, _logImageStore.get(sourceEntry));
  }
  _wiredCollapsibleLogEntries.add(entry);
  entry.addEventListener('click', (event) => {
    if (event.target?.closest?.('a, button:not(.collapse-toggle), input, textarea, select')) return;
    const selection = window.getSelection();
    if (!event.target?.closest?.('.collapse-toggle') && selection && !selection.isCollapsed
        && entry.contains(selection.anchorNode)) return;
    const expanding = !entry.classList.contains('expanded');
    entry.classList.toggle('expanded', expanding);
    entry.querySelector(':scope > button.collapse-toggle')?.setAttribute('aria-expanded', String(expanding));
    if (expanding) appendDeferredLogImages(entry, cnt);
  });
}

function wireSessionWindowLogClone(clone, sourceEntry) {
  if (!clone) return;
  copyLogEntryCopyText(sourceEntry, clone);
  wireLogCopyButton(clone);
  if (clone.classList.contains('command-output-group')) {
    wireCommandOutputGroupClone(clone, sourceEntry);
    return;
  }
  if (clone.classList.contains('diff-log-entry')) {
    wireDiffLogEntry(clone);
    return;
  }
  if (clone.classList.contains('reasoning-log-entry')) {
    wireReasoningLogClone(clone, sourceEntry);
    return;
  }
  if (!clone.classList.contains('collapsible')) return;
  wireCollapsibleLogEntry(clone, clone.querySelector('.log-content'), sourceEntry);
}

function stableStringHash(value) {
  let hash = 0;
  const text = String(value || '');
  for (let i = 0; i < text.length; i++) {
    hash = ((hash << 5) - hash) + text.charCodeAt(i);
    hash |= 0;
  }
  return hash;
}

// Stable hash-to-hue mapping so each host gets its own visually
// distinct badge color. Saturation is intentionally low so the pills
// recede as backgrounds next to the log-level colors (info/model/
// agent/etc.) rather than competing with them for attention.
function hostBadgeColor(hostId) {
  const hash = stableStringHash(hostId);
  const hue = ((hash % 360) + 360) % 360;
  return `hsl(${hue}, 32%, 58%)`;
}

const SESSION_BADGE_PALETTE = [
  { bg: 'rgba(137, 180, 250, 0.20)', border: 'rgba(137, 180, 250, 0.65)', fg: '#b4c9ff' },
  { bg: 'rgba(166, 227, 161, 0.18)', border: 'rgba(166, 227, 161, 0.62)', fg: '#b8efb3' },
  { bg: 'rgba(249, 226, 175, 0.19)', border: 'rgba(249, 226, 175, 0.62)', fg: '#f6dfa8' },
  { bg: 'rgba(245, 194, 231, 0.18)', border: 'rgba(245, 194, 231, 0.62)', fg: '#f2bfe3' },
  { bg: 'rgba(148, 226, 213, 0.18)', border: 'rgba(148, 226, 213, 0.62)', fg: '#a7eee2' },
  { bg: 'rgba(250, 179, 135, 0.19)', border: 'rgba(250, 179, 135, 0.62)', fg: '#f7b486' },
  { bg: 'rgba(203, 166, 247, 0.18)', border: 'rgba(203, 166, 247, 0.62)', fg: '#d5b8ff' },
  { bg: 'rgba(137, 220, 235, 0.18)', border: 'rgba(137, 220, 235, 0.62)', fg: '#9beaff' },
  { bg: 'rgba(243, 139, 168, 0.18)', border: 'rgba(243, 139, 168, 0.62)', fg: '#f5a0bb' },
  { bg: 'rgba(180, 190, 254, 0.18)', border: 'rgba(180, 190, 254, 0.62)', fg: '#c3caff' },
  { bg: 'rgba(255, 213, 128, 0.18)', border: 'rgba(255, 213, 128, 0.62)', fg: '#ffd993' },
  { bg: 'rgba(120, 220, 170, 0.18)', border: 'rgba(120, 220, 170, 0.62)', fg: '#94e8bd' },
];
const sessionBadgeStyles = new Map();
const usedSessionBadgePaletteIndexes = new Set();

function allocateSessionBadgeStyle(sessionId) {
  const sid = String(sessionId || '');
  if (sessionBadgeStyles.has(sid)) return sessionBadgeStyles.get(sid);
  const hash = stableStringHash(sid);
  const palette = SESSION_BADGE_PALETTE;
  let style = null;
  if (usedSessionBadgePaletteIndexes.size < palette.length) {
    const start = ((hash % palette.length) + palette.length) % palette.length;
    for (let i = 0; i < palette.length; i++) {
      const idx = (start + i) % palette.length;
      if (usedSessionBadgePaletteIndexes.has(idx)) continue;
      usedSessionBadgePaletteIndexes.add(idx);
      style = palette[idx];
      break;
    }
  }
  if (!style) {
    const hue = ((hash % 360) + 360) % 360;
    style = {
      bg: `hsla(${hue}, 46%, 42%, 0.22)`,
      border: `hsla(${hue}, 58%, 64%, 0.64)`,
      fg: `hsl(${hue}, 76%, 78%)`,
    };
  }
  sessionBadgeStyles.set(sid, style);
  return style;
}

function clearSessionBadgeStyle(el) {
  if (!el) return;
  el.style.removeProperty('--session-badge-bg');
  el.style.removeProperty('--session-badge-border');
  el.style.removeProperty('--session-badge-fg');
}

function applySessionBadgeStyle(el, sessionId) {
  if (!el) return;
  if (!sessionId) {
    clearSessionBadgeStyle(el);
    return;
  }
  const style = allocateSessionBadgeStyle(sessionId);
  el.style.setProperty('--session-badge-bg', style.bg);
  el.style.setProperty('--session-badge-border', style.border);
  el.style.setProperty('--session-badge-fg', style.fg);
}

function shortSessionId(sessionId) {
  return String(sessionId || '').slice(0, 8);
}

function setDaemonSessionId(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const previous = daemonSessionFullId;
  daemonSessionFullId = sid;
  if (previous && previous !== sid) {
    markSessionWindowsDetachedAfterDaemonRestart();
  }
  const el = document.getElementById('sb-session');
  if (el) {
    el.textContent = shortSessionId(sid);
    el.title = sid;
  }
  updateTaskTargetChip();
  stationScheduleUpdate();
}

function applySessionIdentity(meta = {}) {
  const sid = String(meta.session_id || meta.intendant_session_id || '').trim();
  let backendSessionId = String(meta.backend_session_id || meta.backendSessionId || '').trim();
  const backendSource = String(meta.backend_source || meta.backendSource || meta.source || '').trim();
  // Placeholder thread ids (Claude Code before its stream announces the
  // real session id) must never become a backend alias: status routing
  // would retarget at a window that never materializes, and the ghost
  // window it conjures can steal the prompt target. Old session logs and
  // scraped debug lines still carry the placeholder, so filter centrally.
  if (backendSessionId === 'claude-code-session') backendSessionId = '';
  if (!sid || (!backendSessionId && !backendSource)) return;
  const wrapperMeta = sessionMetadataById.get(sid) || {};
  const next = {
    ...(backendSessionId ? { backendSessionId } : {}),
    ...(backendSource ? { backendSource, source: backendSource } : {}),
    ...(meta.backend_source_label || meta.backendSourceLabel ? { sourceLabel: meta.backend_source_label || meta.backendSourceLabel } : {}),
  };
  sessionMetadataById.set(sid, { ...wrapperMeta, ...next });
  if (backendSessionId) {
    const backendMeta = sessionMetadataById.get(backendSessionId) || {};
    const capabilities = backendMeta.capabilities || wrapperMeta.capabilities || null;
    sessionMetadataById.set(backendSessionId, {
      ...backendMeta,
      intendantSessionId: sid,
      ...(backendSource ? { backendSource, source: backendSource } : {}),
      ...(capabilities ? { capabilities } : {}),
    });
    if (sessionWindows.has(backendSessionId)) {
      updateSessionWindow(backendSessionId, {
        ...(backendSource ? { backendSource, source: backendSource } : {}),
        ...(capabilities ? { capabilities } : {}),
      });
    }
  }
  const externalSource = normalizeAgentId(backendSource);
  if (externalSource && backendSessionId && backendSessionId !== sid) {
    retireExternalWrapperSessionWindow(sid, backendSessionId);
  } else if (sessionWindows.has(sid)) {
    updateSessionWindow(sid, next);
  }
  // Vitals arrive keyed to the wrapper/log id (the git prober registers
  // that id) and fan out through the identity group AS CACHED AT ARRIVAL.
  // A window keyed by the backend-native id from birth (Codex announces
  // its thread id before turn 1) therefore missed every vitals emission
  // sent before this linkage landed — and, because the hub emits on
  // change only, stayed chip-less until the next change. Re-fan now that
  // the group is known.
  if (typeof refanSessionVitalsForIdentityGroup === 'function') {
    refanSessionVitalsForIdentityGroup(sid);
  }
  persistSessionWindowState();
  updateTaskTargetChip();
  stationScheduleUpdate();
}

function applySessionIdentitiesFromReplayEntries(entries) {
  if (!Array.isArray(entries)) return;
  for (const entry of entries) {
    if (entry?.event !== 'session_identity') continue;
    applySessionIdentity(entry);
  }
}

function applyExternalIdentityFromLogEntry(entry = {}) {
  const message = String(entry?.message || entry?.data?.message || '').trim();
  if (!message) return false;
  let backendSessionId = '';
  let source = '';
  const modeMatch = message.match(/^Mode:\s*external agent\s*\(([^)]+)\).*?\bthread:\s*([^\s,]+)/i);
  if (modeMatch) {
    source = normalizeAgentId(modeMatch[1]);
    backendSessionId = modeMatch[2];
  } else {
    const threadMatch = message.match(/^External agent thread:\s*([^\s,]+)/i);
    if (threadMatch) backendSessionId = threadMatch[1];
  }
  if (!backendSessionId) return false;
  source = source || normalizeAgentId(
    entry?.backend_source ||
    entry?.backendSource ||
    entry?.source ||
    currentExternalAgent ||
    controlCurrentBackend ||
    ''
  );
  const wrapperSessionId = String(
    entry?.session_id ||
    entry?.sessionId ||
    entry?.intendant_session_id ||
    entry?.intendantSessionId ||
    daemonSessionFullId ||
    ''
  ).trim();
  if (!wrapperSessionId || !source) return false;
  applySessionIdentity({
    session_id: wrapperSessionId,
    backend_session_id: backendSessionId,
    source,
  });
  return true;
}

function applyExternalIdentitiesFromLogEntries(entries) {
  if (!Array.isArray(entries)) return;
  for (const entry of entries) {
    applyExternalIdentityFromLogEntry(entry);
  }
}

function externalSourceForSessionWindow(sessionId, win = null) {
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

function sessionMetadataStatusIsTerminal(session = {}) {
  const status = String(
    session.status ||
    session.intendant_status ||
    session.intendantStatus ||
    ''
  ).trim().toLowerCase();
  return status === 'abandoned' || status === 'deleted' || status === 'missing';
}

function clearStaleSessionWindowDetached(sessionId, reason = '') {
  const sid = String(sessionId || '').trim();
  if (!sid || !sessionWindows.has(sid) || !sessionWindowIsDetached(sid)) return;
  setSessionWindowDetached(sid, false, reason || 'session is attached');
}

function setSessionWindowDetached(sessionId, detached, reason = '') {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const meta = sessionMetadataById.get(sid) || {};
  const next = {
    ...meta,
    detached: !!detached,
    managed: !detached,
    ...(reason ? { detachReason: reason } : {}),
  };
  if (detached) {
    if (!meta.detachedCapabilities) {
      next.detachedPreviousCapabilities = meta.capabilities || null;
    }
    next.capabilities = {
      ...(meta.capabilities || {}),
      steer: false,
      interrupt: false,
    };
    next.detachedCapabilities = true;
  } else if (next.detachReason) {
    delete next.detachReason;
  }
  if (!detached && next.detachedCapabilities) {
    if (next.detachedPreviousCapabilities) {
      next.capabilities = next.detachedPreviousCapabilities;
    } else {
      delete next.capabilities;
    }
    delete next.detachedCapabilities;
    delete next.detachedPreviousCapabilities;
  }
  sessionMetadataById.set(sid, next);
  updateSessionWindowActionMenuVisibility(sid);
  if (detached) clearSessionWindowPendingActive(sid, 'idle');
  updateStopButtonVisibility(currentPhase);
  updateSubmitButtonLabel(currentPhase);
  persistSessionWindowState();
}

function markSessionWindowsDetachedAfterDaemonRestart() {
  let detachedAny = false;
  for (const [sid, win] of sessionWindows) {
    if (!externalSourceForSessionWindow(sid, win)) continue;
    setSessionWindowDetached(sid, true, 'daemon restarted');
    detachedAny = true;
  }
  if (detachedAny) updateTaskTargetChip();
}

function sessionWindowIsDetached(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return false;
  const meta = sessionMetadataById.get(sid) || {};
  return meta.detached === true || meta.managed === false;
}

function externalBackendAliasForSession(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const meta = sessionMetadataById.get(sid) || {};
  const backendSessionId = String(meta.backendSessionId || '').trim();
  const source = externalSourceForSessionWindow(sid);
  if (!backendSessionId || backendSessionId === sid || !source) return null;
  return { backendSessionId, source };
}

function sessionWindowTargetForLogSession(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return '';
  const alias = externalBackendAliasForSession(sid);
  return alias?.backendSessionId || sid;
}

function sessionWindowRestoreIsInFlightFor(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return false;
  if (sessionWindowRestoreInFlight.has(sid)) return true;
  for (const inflightSid of sessionWindowRestoreInFlight) {
    const targetSid = sessionWindowTargetForLogSession(inflightSid);
    if (targetSid && targetSid === sid) return true;
  }
  return false;
}

function statusSessionWindowTarget(sessionId) {
  const sid = String(sessionId || '').trim();
  const target = sessionWindowTargetForLogSession(sid);
  // An alias with no materialized window (e.g. a backend placeholder id
  // recorded before the real native id was known) must not swallow phase
  // updates while a window for the raw session id is on screen.
  if (target !== sid && !sessionWindows.has(target) && sessionWindows.has(sid)) return sid;
  return target;
}

function shouldMaterializeStatusSessionWindow(sessionId) {
  const sid = statusSessionWindowTarget(sessionId);
  if (!sid || sid === daemonSessionFullId) return false;
  const win = sessionWindows.get(sid);
  if (win) return true;
  return !!externalSourceForSessionWindow(sid, win);
}

function shouldApplyStatusPhaseForSession(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid || sid === daemonSessionFullId) return true;
  const targetSid = statusSessionWindowTarget(sid);
  return !!targetSid
    && shouldMaterializeStatusSessionWindow(targetSid)
    && targetSid === resolvePromptTargetSessionId();
}

function recordRecentSessionStatusPhase(sessionId, phase) {
  const sid = String(sessionId || '').trim();
  if (!sid || sid === daemonSessionFullId || !phase) return;
  const targetSid = statusSessionWindowTarget(sid) || sid;
  const record = { phase: normalizeSessionPhase(phase), at: Date.now() };
  recentSessionStatusPhases.set(sid, record);
  if (targetSid && targetSid !== sid) recentSessionStatusPhases.set(targetSid, record);
}

function recentSessionStatusPhase(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return '';
  const record = recentSessionStatusPhases.get(sid);
  if (!record) return '';
  if (Date.now() - record.at > SESSION_ATTACH_STATUS_FRESH_MS) {
    recentSessionStatusPhases.delete(sid);
    return '';
  }
  return record.phase || '';
}

function attachedSessionPhase(sessionId) {
  return recentSessionStatusPhase(sessionId) || 'idle';
}

function hasSessionLifecycleTask(task) {
  return String(task || '').trim().length > 0;
}

function focusSessionWindowFromLifecycle(sessionId, options = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const currentTarget = String(
    options.currentTarget === undefined ? resolvePromptTargetSessionId() : options.currentTarget
  ).trim();
  const force = !!options.force;
  const shouldFocus = force || !currentTarget || currentTarget === sid;
  if (shouldFocus && (!processingLogReplay || !foregroundSessionFullId || force)) {
    focusSessionWindow(sid);
    return true;
  } else {
    updateTaskTargetChip();
    return false;
  }
}

function retargetSessionWindowLogEntry(entry, sessionId) {
  const sid = String(sessionId || '').trim();
  if (!entry || !sid) return;
  entry.dataset.sessionId = sid;
  const badge = entry.querySelector(':scope > .log-session');
  if (badge) {
    renderSessionIdentity(badge, sid, { showName: false });
    applySessionBadgeStyle(badge, sid);
  }
  const edit = entry.querySelector(':scope > .log-edit-message');
  if (edit) edit.dataset.sessionId = sid;
  applyPromptTargetLogSessionBadgeState(entry);
}

function transferSessionWindowHistory(fromWin, toWin, targetSessionId) {
  if (!fromWin || !toWin || fromWin === toWin) return;
  const sourceHistory = ensureSessionWindowHistory(fromWin);
  if (!sourceHistory.length) return;
  const targetHistory = ensureSessionWindowHistory(toWin);
  const seen = new Set(targetHistory);
  const shouldFollow = sessionWindowShouldFollowNextOutput(toWin);
  for (const entry of sourceHistory) {
    if (!entry || seen.has(entry)) continue;
    retargetSessionWindowHistoryItem(entry, targetSessionId);
    targetHistory.push(prepareSessionWindowHistoryItem(entry));
    seen.add(entry);
  }
  sourceHistory.length = 0;
  renderSessionWindowTail(toWin);
  applySessionWindowOutputScroll(toWin, shouldFollow);
}

function retireExternalWrapperSessionWindow(wrapperId, backendId) {
  const wrapperSid = String(wrapperId || '').trim();
  const backendSid = String(backendId || '').trim();
  if (!wrapperSid || !backendSid || wrapperSid === backendSid) return;
  const wrapperWin = sessionWindows.get(wrapperSid);
  if (!wrapperWin) return;

  const wrapperMeta = sessionMetadataById.get(wrapperSid) || {};
  const backendMeta = sessionMetadataById.get(backendSid) || {};
  const source = externalSourceForSessionWindow(wrapperSid, wrapperWin)
    || externalSourceForSessionWindow(backendSid);
  const phase = processingLogReplay
    ? 'idle'
    : (wrapperWin.phase || backendMeta.phase || 'idle');
  const backendWin = ensureSessionWindow(backendSid, {
    ...wrapperMeta,
    ...backendMeta,
    ...(source ? { source, backendSource: source } : {}),
    phase,
    ended: wrapperWin.ended,
  });
  transferSessionWindowHistory(wrapperWin, backendWin, backendSid);
  wrapperWin.logResizeObserver?.disconnect();
  wrapperWin.el.remove();
  sessionWindows.delete(wrapperSid);
  if (maximizedSessionWindowId === wrapperSid) maximizedSessionWindowId = backendSid;
  const wasForeground = foregroundSessionFullId === wrapperSid;
  const wasCurrent = currentSessionFullId === wrapperSid;
  if (wasForeground) foregroundSessionFullId = backendSid;
  if (wasCurrent) currentSessionFullId = backendSid;
  if (wasForeground || wasCurrent) {
    focusSessionWindow(backendSid);
  } else {
    updateTaskTargetChip();
  }
  updateSessionWindowMaximizeState();
  syncSessionWindowGridControls();
  syncSessionWindowMetadataRefresh();
  scheduleSessionRelationshipRender();
  persistSessionWindowState();
}

function phaseKey(phase) {
  return String(phase || 'idle').toLowerCase().trim().replace(/-/g, '_');
}

function isWaitingFollowUpPhase(phase) {
  const p = phaseKey(phase);
  return p === 'waiting_followup' || p === 'waiting_follow_up';
}

function normalizeSessionPhase(phase) {
  const p = phaseKey(phase);
  if (p === 'running_agent') return 'running';
  if (isWaitingFollowUpPhase(p)) return 'idle';
  return p || 'idle';
}

function sessionPhaseClass(phase) {
  const p = normalizeSessionPhase(phase);
  if (isAgentActivePhase(p)) return 'active';
  if (p.startsWith('waiting')) return 'waiting';
  if (p === 'done' || p === 'idle' || p === 'interrupted') return 'done';
  return '';
}

function hasPendingActiveSessionWindow(sessionId) {
  const sid = String(sessionId || '').trim();
  const win = sid ? sessionWindows.get(sid) : null;
  if (!win || !win.pendingActiveUntil) return false;
  if (win.pendingActiveUntil <= Date.now()) {
    win.pendingActiveUntil = 0;
    return false;
  }
  return true;
}

function isSessionWindowEffectivelyActive(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return isAgentActivePhase(currentPhase);
  if (hasPendingActiveSessionWindow(sid)) return true;
  const win = sessionWindows.get(sid);
  if (!win || !win.phase) return false;
  const phase = win.phase;
  return isAgentActivePhase(phase);
}

function hasActiveSessionWindowExcept(sessionId) {
  const exceptSid = String(sessionId || '').trim();
  for (const [sid, win] of sessionWindows) {
    if (!win || sid === exceptSid || win.ended) continue;
    if (hasPendingActiveSessionWindow(sid) || isAgentActivePhase(win.phase)) return true;
  }
  return false;
}

function isSteerPhase(phase) {
  const p = phaseKey(phase);
  return isAgentActivePhase(p) && p !== 'interrupting';
}

function isSessionWindowSteerActive(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return isSteerPhase(currentPhase);
  if (hasPendingActiveSessionWindow(sid)) return true;
  const win = sessionWindows.get(sid);
  if (!win || !win.phase) return false;
  // An external session still parked on its optimistic 'thinking' after the
  // pending window expired is UNCERTAIN, not known-active: route the next
  // message as a plain follow-up instead of a steer. (A wrong follow-up
  // just starts the turn; a wrong steer stalls in the 2s fallback and is
  // logged with steer semantics — the confusing case users hit.)
  if (win.optimisticActiveExpired && normalizeSessionPhase(win.phase) === 'thinking') {
    // Wire-fact override: a live activity section is first-hand evidence
    // from the backend's own stream that the turn is really running (or
    // really rate-limited) — the uncertainty the demotion guards against
    // doesn't exist, so steer semantics stay.
    const activity = typeof sessionWireActivity === 'function'
      ? sessionWireActivity(sid)
      : null;
    if (activity && String(activity.state || 'idle') !== 'idle') {
      return isSteerPhase(win.phase);
    }
    return false;
  }
  return isSteerPhase(win.phase);
}

// Server status updates name their session: keep that window's phase
// truthful even when it is not the prompt target (the global banner stays
// gated on the target in the set_phase command). A server phase is
// authoritative — it also retires the optimistic-active guard.
//
// The session id must go through the identity translation: external
// sessions re-key their window to the backend-native id while server
// status events keep riding the wrapper/log id. A direct lookup missed
// the re-keyed window, so its phase stayed optimistic forever — which is
// what parked the composer in follow-up mode ("steering doesn't work")
// via the optimistic-expired steer gate.
function applyServerPhaseToSessionWindow(sessionId, phase) {
  const sid = String(sessionId || '').trim();
  if (!sid || !phase) return;
  const targetSid = (typeof sessionWindowTargetForLogSession === 'function'
    && sessionWindowTargetForLogSession(sid)) || sid;
  const win = sessionWindows.get(targetSid);
  if (!win) return;
  win.optimisticActiveExpired = false;
  if (!isAgentActivePhase(normalizeSessionPhase(phase))) win.pendingActiveUntil = 0;
  // A pending follow-up row's message became this turn's input the moment
  // the session went active — retire it as delivered. (The daemon lane's
  // task-envelope channel drops follow_up ids, so no FollowUpStatus echo
  // will ever come for these; without this the row sat at ⏳ forever.)
  if (isAgentActivePhase(normalizeSessionPhase(phase))
      && typeof retirePendingFollowUpRowsForSession === 'function') {
    retirePendingFollowUpRowsForSession(targetSid, sid);
  }
  updateSessionWindow(targetSid, { phase });
}

