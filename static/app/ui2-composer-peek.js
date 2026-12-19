// ── composer conversation peek ─────────────────────────────────────────
// A transient sheet floating above the dock: the prompt-target session's
// transcript tail, live, with tap-through to the full Activity view. The
// peek is a read-only mirror — entries are clones of the target window's
// log (the appendLogEntryToSessionWindow precedent: cloneNode + strip
// ids), so it never mutates session state; interactive affordances that
// need the live wiring (collapse, copy, retry) are hidden by the peek
// stylesheet in favor of "Open in Activity".
// MINIMIZED target: a minimized window keeps its transcript UNMOUNTED
// (data-only appends; 41's setSessionWindowMinimized), so the clone
// mirror has nothing to mirror. The peek then materializes its tail
// straight from win.logHistory via the record builder — the same nodes
// restore would mount — and re-renders on the
// 'ui2:session-window-history-append' signal the data-only append paths
// dispatch (no DOM mutations means the MutationObserver never fires).
// Chosen over "restore the window for the peek": peeking must not undo
// the user's (or the auto-rule's) minimize.
// Boot follows the ui2-chrome single-boot idiom; every entry point is a
// no-op when the mount is missing so a stub build stays inert.
{
  const PEEK_TAIL_CAP = 12;
  const PEEK_RENDER_THROTTLE_MS = 120;
  // Chrome's phase categories that mean "the agent is answering" — the
  // auto-open signal. `waiting` is excluded: approvals/questions already
  // have their own attention surfaces.
  const PEEK_WORKING_CATS = new Set(['thinking', 'running']);

  let peekBarEl = null;
  let peekRoot = null;
  let peekList = null;
  let peekBadge = null;
  let peekPhaseDot = null;
  let peekPhaseText = null;
  let peekHeaderEl = null;
  let peekOpenBtn = null;
  let peekOpenLabelEl = null;

  let peekBoundSid = '';
  let peekBoundLog = null;
  let peekRendered = []; // [{ source, clone }] in list order
  let peekFollow = true;
  // Explicit close is real state, not a render artifact: every automatic
  // open stays suppressed until a deliberate trigger clears it — the
  // working streak ending (so a NEW turn may auto-open), the prompt
  // target changing, or the user re-entering the dock from outside via a
  // gesture off the peek (the focusin entry in peekWire). Renders and
  // live events for the target must never resurrect a dismissed peek —
  // otherwise the next phase mutation would fight the user's dismissal.
  let peekDismissed = false;
  let peekLastTarget = '';
  let peekLastPhaseCat = null;
  let peekFlushTimer = 0;
  let peekPendingStructural = false;
  const peekPendingDirty = new Set();

  function peekIsOpen() {
    return !!peekRoot && !peekRoot.hidden;
  }

  function peekComposerPill() {
    return document.documentElement.dataset.composerState === 'pill';
  }

  function peekTargetSid() {
    return typeof resolvePromptTargetSessionId === 'function'
      ? (resolvePromptTargetSessionId() || '') : '';
  }

  function peekTargetWindow(sid) {
    return (sid && typeof sessionWindows !== 'undefined')
      ? (sessionWindows.get(sid) || null) : null;
  }

  function peekCloneEntry(source) {
    const clone = source.cloneNode(true);
    clone.removeAttribute('id');
    clone.querySelectorAll('[id]').forEach(el => el.removeAttribute('id'));
    return clone;
  }

  function peekTailSources() {
    if (!peekBoundLog) return [];
    const out = [];
    for (let node = peekBoundLog.lastElementChild; node && out.length < PEEK_TAIL_CAP; node = node.previousElementSibling) {
      if (node.classList.contains('session-window-empty')) continue;
      out.push(node);
    }
    return out.reverse();
  }

  // Minimized-target fallback: the bound log is unmounted, so build the
  // tail from win.logHistory records — node-backed items clone their
  // retained node, record-backed items go through the same record
  // builder restore uses. Fresh nodes every render (no reconcile): the
  // tail is ≤ PEEK_TAIL_CAP entries behind a 120ms throttle, and the
  // surgical reconcile exists for aria-live continuity on the LIVE
  // mirror, which this lane is not.
  function peekMaterializedTail() {
    const win = peekTargetWindow(peekBoundSid);
    if (!win || !win.minimized || !Array.isArray(win.logHistory) || win.logHistory.length === 0) {
      return [];
    }
    if (typeof buildSessionWindowLogEntry !== 'function') return [];
    const out = [];
    for (let i = win.logHistory.length - 1; i >= 0 && out.length < PEEK_TAIL_CAP; i--) {
      const item = win.logHistory[i];
      let node = null;
      try {
        if (typeof sessionWindowHistoryNode === 'function' && sessionWindowHistoryNode(item)) {
          node = peekCloneEntry(sessionWindowHistoryNode(item));
        } else {
          const record = typeof sessionWindowHistoryRecord === 'function'
            ? sessionWindowHistoryRecord(item) : null;
          if (record) node = buildSessionWindowLogEntry(record);
        }
      } catch (_) { node = null; }
      if (node) out.push(node);
    }
    return out.reverse();
  }

  function peekEmptyText() {
    if (!peekBoundLog) return 'No transcript yet — send a message below.';
    const ph = peekBoundLog.querySelector('.session-window-empty');
    if (ph && ph.classList.contains('session-window-empty-loading')) return 'Loading transcript…';
    if (ph && ph.classList.contains('session-window-empty-error')) {
      // Same visibility rule as the window placeholder: name the reason
      // (win.hydrateError, the source the placeholder rendered from)
      // instead of a generic line.
      const win = peekTargetWindow(peekBoundSid);
      const reason = String((win && win.hydrateError) || '').trim();
      return reason
        ? `Transcript failed to load — ${reason} (open Activity to retry)`
        : 'Transcript failed to load — open Activity to retry.';
    }
    return 'No output yet';
  }

  // The container-level "more below" fade must never obscure the tail:
  // it shows only while unread content sits below the viewport and goes
  // away at scroll-bottom. Re-synced on scroll and after every render
  // (content growth changes scrollHeight without firing scroll).
  function peekSyncMoreBelow() {
    if (!peekRoot || !peekList) return;
    const more = peekList.scrollHeight - peekList.scrollTop - peekList.clientHeight > 1;
    peekRoot.classList.toggle('ui2-peek-more-below', more);
  }

  function peekRenderTail() {
    if (!peekList || !peekIsOpen()) return;
    const sources = peekTailSources();
    if (sources.length === 0) {
      peekRendered = [];
      peekPendingDirty.clear();
      const materialized = peekMaterializedTail();
      if (materialized.length > 0) {
        peekList.replaceChildren(...materialized);
        if (peekFollow) peekList.scrollTop = peekList.scrollHeight;
        peekSyncMoreBelow();
        return;
      }
      const empty = document.createElement('div');
      empty.className = 'ui2-peek-empty';
      empty.textContent = peekEmptyText();
      peekList.replaceChildren(empty);
      peekSyncMoreBelow();
      return;
    }
    const prev = new Map(peekRendered.map(r => [r.source, r]));
    const next = [];
    for (const source of sources) {
      const kept = prev.get(source);
      if (kept && !peekPendingDirty.has(source)) {
        next.push(kept);
        continue;
      }
      const clone = peekCloneEntry(source);
      next.push({ source, clone });
    }
    peekRendered = next;
    // Surgical reconcile instead of replaceChildren: kept nodes never
    // leave the DOM, so the aria-live list announces genuinely new
    // entries instead of re-reading the whole tail on every append.
    const keep = new Set(next.map(r => r.clone));
    for (let child = peekList.firstElementChild; child;) {
      const drop = child;
      child = child.nextElementSibling;
      if (!keep.has(drop)) drop.remove();
    }
    let cursor = peekList.firstElementChild;
    for (const r of next) {
      if (r.clone === cursor) cursor = cursor.nextElementSibling;
      else peekList.insertBefore(r.clone, cursor);
    }
    peekPendingDirty.clear();
    if (peekFollow) peekList.scrollTop = peekList.scrollHeight;
    peekSyncMoreBelow();
  }

  function peekFlush() {
    peekFlushTimer = 0;
    if (!peekIsOpen()) {
      peekPendingStructural = false;
      peekPendingDirty.clear();
      return;
    }
    if (peekPendingStructural) {
      peekPendingStructural = false;
      peekRenderTail();
      return;
    }
    if (peekPendingDirty.size === 0) return;
    let touched = false;
    for (const r of peekRendered) {
      if (!peekPendingDirty.has(r.source)) continue;
      const clone = peekCloneEntry(r.source);
      r.clone.replaceWith(clone);
      r.clone = clone;
      touched = true;
    }
    peekPendingDirty.clear();
    if (touched) {
      if (peekFollow) peekList.scrollTop = peekList.scrollHeight;
      peekSyncMoreBelow();
    }
  }

  function peekSchedule() {
    if (peekFlushTimer || !peekIsOpen()) return;
    peekFlushTimer = setTimeout(peekFlush, PEEK_RENDER_THROTTLE_MS);
  }

  // Command-output groups and edit/superseded markers mutate entries in
  // place (no childList change on the log), so the observer watches the
  // subtree and patches just the touched entries; only additions/removals
  // on the log itself re-render the tail.
  const peekLogObserver = new MutationObserver(records => {
    for (const record of records) {
      if (record.target === peekBoundLog) {
        if (record.type === 'childList') peekPendingStructural = true;
        continue;
      }
      let node = record.target;
      while (node && node.parentNode !== peekBoundLog) node = node.parentNode;
      if (node) peekPendingDirty.add(node);
    }
    if (peekPendingStructural || peekPendingDirty.size) peekSchedule();
  });

  function peekBind(sid) {
    if (peekBadge) {
      peekBadge.hidden = !sid;
      if (typeof renderSessionIdentity === 'function') {
        renderSessionIdentity(peekBadge, sid, { order: 'name-id', titlePrefix: 'Prompt target' });
      }
      if (typeof applySessionBadgeStyle === 'function') applySessionBadgeStyle(peekBadge, sid);
    }
    const win = peekTargetWindow(sid);
    const log = win ? win.log : null;
    if (sid === peekBoundSid && log === peekBoundLog) return;
    peekLogObserver.disconnect();
    peekBoundSid = sid;
    peekBoundLog = log;
    peekRendered = [];
    peekPendingDirty.clear();
    peekPendingStructural = false;
    if (peekBoundLog) {
      peekLogObserver.observe(peekBoundLog, {
        childList: true, subtree: true, characterData: true, attributes: true,
      });
      if (typeof hydrateSessionWindowIfEmpty === 'function') {
        Promise.resolve(hydrateSessionWindowIfEmpty(sid)).catch(() => {}).finally(() => {
          if (peekBoundSid === sid) peekRenderTail();
        });
      }
    }
    peekRenderTail();
  }

  // The Focus timeline already shows the prompt target. A second copy
  // obscures the very conversation being answered, especially on phones.
  function peekTargetInFocus(sid) {
    return activeTab === 'activity' && activeActivitySubtab === 'log'
      && !!peekTargetWindow(sid)?.el?.classList.contains('ui2-focus-window');
  }

  function peekOpen() {
    if (!peekRoot || peekIsOpen() || peekComposerPill()) return;
    const sid = peekTargetSid();
    if (!sid || peekTargetInFocus(sid)) return;
    peekFollow = true;
    peekRoot.hidden = false;
    peekSyncOpenLabel();
    peekBind(sid);
    peekRenderTail();
  }

  function peekClose(dismissed) {
    if (!peekRoot || peekRoot.hidden) return;
    peekRoot.hidden = true;
    if (dismissed) peekDismissed = true;
    peekLogObserver.disconnect();
    peekBoundSid = '';
    peekBoundLog = null;
    peekRendered = [];
    peekPendingDirty.clear();
    peekPendingStructural = false;
    if (peekFlushTimer) {
      clearTimeout(peekFlushTimer);
      peekFlushTimer = 0;
    }
    if (peekList) peekList.replaceChildren();
    peekRoot.classList.remove('ui2-peek-more-below');
  }

  // "Open in Activity" is a lie when the user is ALREADY on Activity —
  // there the action is really "reveal the target window in the crowd"
  // (routeTo is a near-no-op; the scroll-into-view is the payload).
  // Same action, honest words per context.
  function peekSyncOpenLabel() {
    if (!peekOpenBtn || !peekOpenLabelEl) return;
    const pane = document.querySelector('.tab-pane.active');
    const onActivity = !!pane && pane.id === 'tab-activity';
    const label = onActivity ? 'Show session' : 'Open in Activity';
    const title = onActivity
      ? 'Scroll the target session window into view'
      : 'Open the full transcript in Activity';
    peekOpenLabelEl.textContent = label;
    peekOpenBtn.title = title;
    peekOpenBtn.setAttribute('aria-label', label);
    if (peekHeaderEl) peekHeaderEl.title = title;
  }

  function peekOpenInActivity() {
    const sid = peekBoundSid;
    // Dismissal latch on purpose: the user chose the full transcript
    // surface — a live working edge must not reopen the peek over it
    // (the latch clears when the streak ends or the target changes).
    peekClose(true);
    if (typeof routeTo === 'function') routeTo('activity', 'log');
    if (typeof window.focusForegroundSessionWindow === 'function') {
      window.focusForegroundSessionWindow();
    }
    // Landing pulse: in a full grid the jump needs an unmistakable "here"
    // — the target chip's element.animate idiom, sized for a window.
    const win = (sid && typeof sessionWindows !== 'undefined') ? sessionWindows.get(sid) : null;
    const reduced = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    if (win && win.el && win.el.animate && !reduced) {
      const iris = (getComputedStyle(document.documentElement).getPropertyValue('--iris-rgb') || '148, 130, 238').trim();
      try {
        win.el.animate([
          { boxShadow: `0 0 0 0 rgba(${iris}, 0)` },
          { boxShadow: `0 0 0 4px rgba(${iris}, .45)`, offset: 0.3 },
          { boxShadow: `0 0 0 0 rgba(${iris}, 0)` },
        ], { duration: 900, easing: 'ease-in-out' });
      } catch (_) { /* Web Animations unavailable — the focus ring suffices */ }
    }
  }

  function peekOnTargetChip() {
    const sid = peekTargetSid();
    if (sid !== peekLastTarget) {
      peekLastTarget = sid;
      peekDismissed = false;
    }
    if (!sid || peekTargetInFocus(sid)) {
      peekClose(false);
      return;
    }
    if (peekIsOpen()) {
      peekBind(sid);
      return;
    }
    // A target materializing mid-turn is the first-message case: the send
    // happened before any session existed, so the phase edge fired with
    // nothing to show — open now that there is a transcript to watch.
    // Same replay guard as the phase edge: rebinds driven by bootstrap
    // replay are history, not a turn in flight.
    if (typeof processingLogReplay !== 'undefined' && processingLogReplay) return;
    if (PEEK_WORKING_CATS.has(peekLastPhaseCat) && !peekDismissed && !peekComposerPill()) {
      peekOpen();
    }
  }

  function peekOnPhase(banner) {
    const cat = typeof ui2PhaseCategory === 'function'
      ? ui2PhaseCategory(banner.className) : 'idle';
    const label = document.getElementById('phase-text');
    if (peekPhaseDot) peekPhaseDot.dataset.cat = cat;
    if (peekPhaseText) {
      peekPhaseText.textContent = ((label && label.textContent) || 'Idle').trim() || 'Idle';
    }
    const wasWorking = PEEK_WORKING_CATS.has(peekLastPhaseCat);
    const isWorking = PEEK_WORKING_CATS.has(cat);
    peekLastPhaseCat = cat;
    if (!isWorking) {
      if (wasWorking) peekDismissed = false;
      return;
    }
    if (wasWorking || peekDismissed || peekIsOpen() || peekComposerPill()) return;
    // Bootstrap replay re-drives historical phase edges through the
    // mirror — auto-opening on those would pop the peek on every page
    // load of a dashboard with any past task.
    if (typeof processingLogReplay !== 'undefined' && processingLogReplay) return;
    peekOpen();
  }

  // Every explicit dismissal — the ✕, Esc, outside-click, the QA hook —
  // funnels through here so the surfaces cannot drift apart again: latch
  // plus close, plus the ✕'s keep-typing refocus when asked. That refocus
  // is safe against the open-on-focus entry rule only because of the
  // gesture guard in peekWire's focusin handler — add dismissal
  // side-effects here, never at the call sites.
  function peekDismiss(refocus) {
    peekClose(true);
    if (!refocus) return;
    const input = document.getElementById('activity-task-input');
    if (input) input.focus({ preventScroll: true });
  }

  function peekBuild(root) {
    const icon = (name, size) => (typeof ui2Icon === 'function' ? ui2Icon(name, size) : '');
    root.setAttribute('role', 'region');
    root.setAttribute('aria-label', 'Conversation peek');

    const header = document.createElement('div');
    header.className = 'ui2-peek-header';
    header.title = 'Open the full transcript in Activity';

    peekBadge = document.createElement('span');
    peekBadge.className = 'ui2-peek-target task-target-session-badge';
    peekBadge.hidden = true;

    const phase = document.createElement('span');
    phase.className = 'ui2-peek-phase';
    peekPhaseDot = document.createElement('span');
    peekPhaseDot.className = 'ui2-peek-phase-dot';
    peekPhaseDot.dataset.cat = 'idle';
    peekPhaseText = document.createElement('span');
    peekPhaseText.className = 'ui2-peek-phase-text';
    peekPhaseText.textContent = 'Idle';
    phase.appendChild(peekPhaseDot);
    phase.appendChild(peekPhaseText);

    const openBtn = document.createElement('button');
    openBtn.type = 'button';
    openBtn.className = 'ui2-peek-open';
    openBtn.title = 'Open the full transcript in Activity';
    openBtn.setAttribute('aria-label', 'Open in Activity');
    openBtn.innerHTML = icon('external', 12) + '<span class="ui2-peek-open-label">Open in Activity</span>';
    peekHeaderEl = header;
    peekOpenBtn = openBtn;
    peekOpenLabelEl = openBtn.querySelector('.ui2-peek-open-label');

    const closeBtn = document.createElement('button');
    closeBtn.type = 'button';
    closeBtn.className = 'ui2-peek-close';
    closeBtn.title = 'Close conversation peek';
    closeBtn.setAttribute('aria-label', 'Close conversation peek');
    closeBtn.innerHTML = icon('close', 14);

    header.appendChild(peekBadge);
    header.appendChild(phase);
    header.appendChild(openBtn);
    header.appendChild(closeBtn);

    peekList = document.createElement('div');
    peekList.className = 'ui2-peek-list';
    peekList.setAttribute('role', 'log');
    peekList.setAttribute('aria-live', 'polite');
    peekList.setAttribute('aria-label', 'Recent transcript');

    root.appendChild(header);
    root.appendChild(peekList);

    header.addEventListener('click', (e) => {
      if (e.target.closest && e.target.closest('button')) return;
      peekOpenInActivity();
    });
    openBtn.addEventListener('click', (e) => {
      e.stopPropagation();
      peekOpenInActivity();
    });
    closeBtn.addEventListener('click', (e) => {
      e.stopPropagation();
      peekDismiss(true);
    });
    peekList.addEventListener('scroll', () => {
      peekFollow = peekList.scrollTop + peekList.clientHeight >= peekList.scrollHeight - 24;
      peekSyncMoreBelow();
    });
  }

  // Boot autofocus (and any other programmatic focus before the user has
  // touched the page) must not open the peek — a sheet popping over the
  // content on every load of a dashboard with history is a surprise, not
  // an affordance. Focus counts as intent only after a real gesture.
  let peekSawUserGesture = false;
  // Target of the most recent pointerdown/keydown: gesture state the
  // focus-entry rule can trust when focus-event bookkeeping cannot be —
  // WebKit never mouse-focuses buttons, so a focusin caused by clicking
  // the peek's own chrome arrives with a null/outside relatedTarget.
  let peekGestureTarget = null;

  const peekWire = () => {
    const root = document.getElementById('ui2-composer-peek');
    const bar = root ? root.closest('.global-task-bar') : null;
    if (!root || !bar) return;
    peekRoot = root;
    peekBarEl = bar;
    peekBuild(root);

    const noteGesture = (e) => {
      peekSawUserGesture = true;
      peekGestureTarget = e.target instanceof Node ? e.target : null;
    };
    document.addEventListener('pointerdown', noteGesture, { capture: true, passive: true });
    document.addEventListener('keydown', noteGesture, { capture: true });

    bar.addEventListener('focusin', (e) => {
      if (!peekSawUserGesture) return;
      if (peekIsOpen() || peekComposerPill()) return;
      // Focus moving WITHIN the dock (Tab from input to Send, engines
      // that focus buttons on click) is not an entry — reopening there
      // would undo an Esc/× dismissal the user just made.
      if (e.relatedTarget instanceof Node && bar.contains(e.relatedTarget)) return;
      // relatedTarget alone cannot carry that rule on WebKit: Safari
      // never mouse-focuses buttons, so the ✕ handler's keep-typing
      // refocus of the input lands here with a null/body relatedTarget —
      // and used to reopen the sheet in the very click that dismissed it.
      // Gesture state instead of focus-event timing: a focus produced by
      // interacting with the peek itself is peek interaction, never an
      // entry into the composer.
      if (peekGestureTarget && peekRoot.contains(peekGestureTarget)) return;
      // Focus landing on the target-switch chrome is retargeting intent,
      // not composition — opening the peek under that popover just stacks
      // two overlays (and made Esc close the hidden one first).
      const tsw = document.getElementById('ui2-target-switch');
      if (e.target instanceof Node && (
        (tsw && tsw.contains(e.target)) ||
        (e.target.id === 'task-target-switch-btn')
      )) return;
      peekDismissed = false;
      peekOpen();
    });

    // Window-level capture instead of bar-level: capture descends
    // window → bar, so this preempts the composer state machine's
    // Esc-to-pill regardless of listener registration order — one Esc
    // closes the peek, the next one reaches the dock.
    window.addEventListener('keydown', (e) => {
      if (e.key !== 'Escape' || !peekIsOpen()) return;
      // Onion ordering: the target-switch popover is the innermost open
      // surface — its own Esc handling closes it; consuming here would
      // close the peek hidden BEHIND the popover instead.
      const tsw = document.getElementById('ui2-target-switch');
      if (tsw && !tsw.hidden) return;
      if (e.target instanceof Node && peekBarEl.contains(e.target)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        peekDismiss(false);
        return;
      }
      peekDismiss(false);
    }, true);

    document.addEventListener('pointerdown', (e) => {
      if (!peekIsOpen()) return;
      if (e.target instanceof Node && peekBarEl.contains(e.target)) return;
      peekDismiss(false);
    }, true);

    window.addEventListener('ui2:composer-state', (e) => {
      if (((e && e.detail && e.detail.state) || '') === 'pill') peekClose(false);
    });

    // Also handle a tab switch or an initially empty Focus surface that
    // gains its session after the submit/phase event opened the peek.
    const syncSurface = () => {
      if (!peekIsOpen()) return;
      if (peekTargetInFocus(peekBoundSid)) peekClose(false);
      else peekSyncOpenLabel();
    };
    window.addEventListener('ui2:tab-changed', syncSurface);
    const surfaceObserver = new MutationObserver(syncSurface);
    surfaceObserver.observe(document.documentElement, { attributeFilter: ['data-ui2-focus'] });
    surfaceObserver.observe(document.getElementById('activity-subtabs'), { attributeFilter: ['data-active-subtab'] });

    // Minimized-target appends are data-only (no DOM mutations for the
    // log observer to see) — the append paths dispatch this instead;
    // re-render the materialized tail through the same throttle.
    window.addEventListener('ui2:session-window-history-append', (e) => {
      const sid = (e && e.detail && e.detail.sessionId) || '';
      if (!peekIsOpen() || !sid || sid !== peekBoundSid) return;
      peekPendingStructural = true;
      peekSchedule();
    });

    if (typeof ui2Mirror === 'function') {
      ui2Mirror('task-target-chip', peekOnTargetChip);
      ui2Mirror('phase-banner', peekOnPhase);
    }

    // A cold target may grow its window only later (ensureSessionWindow
    // on the first live event) — rebind when the grid gains it.
    const grid = document.getElementById('session-window-grid');
    if (grid) {
      // subtree: windows live inside lane wrappers, not as direct grid
      // children (renderSessionLanes) — childList alone would miss them.
      new MutationObserver(() => {
        if (!peekIsOpen() || !peekBoundSid) return;
        const win = peekTargetWindow(peekBoundSid);
        if (win && win.log !== peekBoundLog) peekBind(peekBoundSid);
      }).observe(grid, { childList: true, subtree: true });
    }

    window.__ui2Peek = {
      isOpen: peekIsOpen,
      open: peekOpen,
      close: () => peekDismiss(false),
      sessionId: () => peekBoundSid,
    };
  };
  if (document.readyState === 'complete') peekWire();
  else document.addEventListener('DOMContentLoaded', peekWire, { once: true });
}
