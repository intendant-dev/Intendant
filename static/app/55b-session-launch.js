// ── New Session launch ──
// The Sessions tab New Session form: agent picker + launch-config
// machinery, unfueled/projectless preflights and banners, spawn notices,
// and startNewSession itself. The fs pickers the form opens (project
// directory, agent binary) stay in 55-files-ide.js — they serve the
// transfers flows too.

function selectedNewSessionCodexCatalogEntry() {
  const selection = document.getElementById('new-session-codex-model-select')?.value || '';
  if (selection === '__custom__') return null;
  const model = selection || newSessionCodexGlobalModel;
  return newSessionCodexModelCatalog
    .filter(entry => entry.id === model || model.startsWith(`${entry.id}-`))
    .sort((a, b) => b.id.length - a.id.length)[0] || null;
}

function populateNewSessionCodexReasoningEfforts() {
  const select = document.getElementById('new-session-codex-reasoning-effort');
  if (!select) return;
  const previous = select.value || '';
  const model = selectedNewSessionCodexCatalogEntry();
  const efforts = model?.reasoning_efforts?.length
    ? model.reasoning_efforts
    : newSessionCodexReasoningEfforts;
  select.replaceChildren();
  const inherit = document.createElement('option');
  inherit.value = '';
  const globalSupported = !model || !newSessionCodexGlobalReasoningEffort ||
    efforts.includes(newSessionCodexGlobalReasoningEffort);
  inherit.textContent = newSessionCodexGlobalReasoningEffort && globalSupported
    ? `Global setting (${newSessionCodexGlobalReasoningEffort})`
    : (model?.default_reasoning_effort
      ? `Model default (${model.default_reasoning_effort})`
      : 'Model / global default');
  select.appendChild(inherit);
  for (const effort of efforts) {
    const option = document.createElement('option');
    option.value = effort;
    option.textContent = effort === 'ultra'
      ? 'ultra — automatic task delegation'
      : effort;
    select.appendChild(option);
  }
  select.value = efforts.includes(previous) ? previous : '';
  if (model && !globalSupported && !select.value && efforts.includes(model.default_reasoning_effort)) {
    // A selected model must not inherit an incompatible global effort (for
    // example Luna under an Ultra global pin). Make its advertised default
    // explicit on the create-session wire instead.
    select.value = model.default_reasoning_effort;
  }
}

function populateControlCodexReasoningEfforts() {
  const select = document.getElementById('control-codex-reasoning');
  if (!select) return;
  const previous = select.value || controlCodexConfig.reasoning_effort || '';
  select.replaceChildren();
  const inherit = document.createElement('option');
  inherit.value = '';
  inherit.textContent = '(default)';
  select.appendChild(inherit);
  for (const effort of newSessionCodexReasoningEfforts) {
    const option = document.createElement('option');
    option.value = effort;
    option.textContent = effort === 'ultra'
      ? 'ultra — automatic task delegation'
      : effort;
    select.appendChild(option);
  }
  select.value = newSessionCodexReasoningEfforts.includes(previous) ? previous : '';
}

function populateNewSessionCodexModelSelect() {
  const select = document.getElementById('new-session-codex-model-select');
  if (!select) return;
  const previous = select.value || '';
  select.replaceChildren();
  const inherit = document.createElement('option');
  inherit.value = '';
  inherit.textContent = newSessionCodexGlobalModel
    ? `Global setting (${newSessionCodexGlobalModel})`
    : 'Global / Codex default';
  select.appendChild(inherit);
  for (const entry of newSessionCodexModelCatalog) {
    const option = document.createElement('option');
    option.value = entry.id;
    option.textContent = `${entry.display_name} — ${entry.id}`;
    select.appendChild(option);
  }
  const custom = document.createElement('option');
  custom.value = '__custom__';
  custom.textContent = 'Custom model id…';
  select.appendChild(custom);
  select.value = previous === '__custom__' || newSessionCodexModelCatalog.some(entry => entry.id === previous)
    ? previous
    : '';
  updateNewSessionCodexCustomModelRow();
  populateNewSessionCodexReasoningEfforts();
}

function updateNewSessionCodexCustomModelRow() {
  const select = document.getElementById('new-session-codex-model-select');
  const row = document.getElementById('new-session-codex-model-custom-row');
  const input = document.getElementById('new-session-codex-model');
  if (!select || !row) return;
  const custom = select.value === '__custom__' && !select.disabled;
  row.classList.toggle('hidden', !custom);
  if (input) input.disabled = !custom;
}

function onNewSessionCodexModelSelectChange() {
  updateNewSessionCodexCustomModelRow();
  populateNewSessionCodexReasoningEfforts();
}
window.onNewSessionCodexModelSelectChange = onNewSessionCodexModelSelectChange;
populateControlCodexReasoningEfforts();
populateNewSessionCodexModelSelect();
populateNewSessionKimiModelSelect();

// The Claude model picker offers version-safe aliases (the CLI resolves
// them to the latest model); the free-text id input only appears behind
// the explicit "Custom model id…" choice.
function updateNewSessionClaudeCustomModelRow() {
  const select = document.getElementById('new-session-claude-model-select');
  const row = document.getElementById('new-session-claude-model-custom-row');
  if (!select || !row) return;
  const custom = select.value === '__custom__' && !select.disabled;
  row.classList.toggle('hidden', !custom);
}
function onNewSessionClaudeModelSelectChange() {
  updateNewSessionClaudeCustomModelRow();
}
window.onNewSessionClaudeModelSelectChange = onNewSessionClaudeModelSelectChange;

// The option list is the daemon-learned catalog from the availability
// rows (card 01KZR0QP9A) — the codex select's pattern, minus any static
// fallback vocabulary: an unknown catalog offers only the global default
// plus the free-text Custom row.
function populateNewSessionKimiModelSelect() {
  const select = document.getElementById('new-session-kimi-model-select');
  if (!select) return;
  populateKimiModelSelect(select, {
    inheritValue: '',
    inheritLabel: newSessionKimiGlobalModel
      ? `Global setting (${newSessionKimiGlobalModel})`
      : 'Global / Kimi default',
  });
  updateNewSessionKimiCustomModelRow();
}

function updateNewSessionKimiCustomModelRow() {
  const select = document.getElementById('new-session-kimi-model-select');
  const row = document.getElementById('new-session-kimi-model-custom-row');
  const input = document.getElementById('new-session-kimi-model');
  if (!select || !row) return;
  const custom = select.value === '__custom__' && !select.disabled;
  row.classList.toggle('hidden', !custom);
  if (input) input.disabled = !custom;
}
function onNewSessionKimiModelSelectChange() {
  updateNewSessionKimiCustomModelRow();
}
window.onNewSessionKimiModelSelectChange = onNewSessionKimiModelSelectChange;

function onNewSessionKimiToolsModeChange() {
  const mode = document.getElementById('new-session-kimi-tools-mode')?.value || 'inherit';
  const input = document.getElementById('new-session-kimi-allowed-tools');
  const appliesToKimi = effectiveNewSessionAgentId() === 'kimi';
  if (input) {
    input.disabled = !appliesToKimi || mode !== 'exact';
    if (appliesToKimi && mode === 'exact') input.focus();
  }
}
window.onNewSessionKimiToolsModeChange = onNewSessionKimiToolsModeChange;

function onNewSessionPiToolsModeChange() {
  const mode = document.getElementById('new-session-pi-tools-mode')?.value || 'inherit';
  const input = document.getElementById('new-session-pi-allowed-tools');
  const appliesToPi = effectiveNewSessionAgentId() === 'pi';
  if (input) {
    input.disabled = !appliesToPi || mode !== 'exact';
    if (appliesToPi && mode === 'exact') input.focus();
  }
}
window.onNewSessionPiToolsModeChange = onNewSessionPiToolsModeChange;

// ── Last-used launch options (per-browser) ──
// The agent picker and the identity-shaped external options (backend,
// binary path, model ids, efforts) reset to their inherit choices on
// every page load, so repeat launches re-select everything. Remember the
// raw control values from the last submitted launch in localStorage (the
// client-toggle tier — the "UI preferences that don't belong in
// intendant.toml" restoreClientToggles covers) and re-apply them at boot.
// Authority/cost knobs (sandbox, approval policy, Claude permission mode,
// managed context, context replay, Fast tier) deliberately stay on the
// settings-seeded flow — resetNewSessionCodexFastModeToDefault after each
// submit is that decision in code — so a one-off escalation never becomes
// a sticky default. Every restored value is validated against the live
// option list before applying and falls back to the inherit default when
// it is gone; applyExternalAgentAvailabilityToNewSessionPicker clears a
// restored backend the daemon later reports missing.
const NEW_SESSION_AGENT_PREFS_KEY = 'intendant_new_session_agent_prefs_v1';
let newSessionAgentPrefsApplied = false;

function loadNewSessionAgentPrefs() {
  try {
    const parsed = JSON.parse(localStorage.getItem(NEW_SESSION_AGENT_PREFS_KEY) || 'null');
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
  } catch (_) {
    return null;
  }
}

function saveNewSessionAgentPrefs() {
  const value = id => document.getElementById(id)?.value ?? '';
  const prefs = {
    agent: value('new-session-agent'),
    command: value('new-session-agent-command').trim(),
    codex_model: value('new-session-codex-model-select'),
    codex_model_custom: value('new-session-codex-model').trim(),
    codex_reasoning_effort: value('new-session-codex-reasoning-effort'),
    claude_model: value('new-session-claude-model-select'),
    claude_model_custom: value('new-session-claude-model').trim(),
    claude_effort: value('new-session-claude-effort'),
    kimi_model: value('new-session-kimi-model-select'),
    kimi_model_custom: value('new-session-kimi-model').trim(),
    kimi_thinking: value('new-session-kimi-thinking'),
    pi_model: value('new-session-pi-model').trim(),
    pi_thinking: value('new-session-pi-thinking'),
    saved_at: new Date().toISOString(),
  };
  try {
    localStorage.setItem(NEW_SESSION_AGENT_PREFS_KEY, JSON.stringify(prefs));
  } catch (_) {
    // Storage denied/full: last-used prefill is best-effort.
  }
}

// Assign a <select> only when the saved value is a real, enabled option —
// a vanished model id or a backend already greyed out by the availability
// probe falls back to the inherit default instead of restoring an invalid
// pick.
function restoreNewSessionSelectValue(id, saved) {
  const select = document.getElementById(id);
  const v = typeof saved === 'string' ? saved : '';
  if (!select || !v) return false;
  const option = [...select.options].find(o => o.value === v);
  if (!option || option.disabled) return false;
  select.value = v;
  return true;
}

function applyNewSessionAgentPrefs() {
  const prefs = loadNewSessionAgentPrefs();
  if (!prefs) return;
  const text = v => (typeof v === 'string' ? v.trim() : '');
  const agentApplied = restoreNewSessionSelectValue('new-session-agent', prefs.agent);
  const externalAgentApplied = agentApplied && !!normalizeAgentId(prefs.agent);
  if (externalAgentApplied) {
    const command = text(prefs.command);
    const commandInput = document.getElementById('new-session-agent-command');
    if (commandInput && command) commandInput.value = command;
  }
  if (restoreNewSessionSelectValue('new-session-codex-model-select', prefs.codex_model)) {
    if (prefs.codex_model === '__custom__') {
      const input = document.getElementById('new-session-codex-model');
      if (input) input.value = text(prefs.codex_model_custom);
    }
    // Recompute the effort options for the restored model before the
    // effort restore below validates against them.
    onNewSessionCodexModelSelectChange();
  }
  restoreNewSessionSelectValue('new-session-codex-reasoning-effort', prefs.codex_reasoning_effort);
  if (restoreNewSessionSelectValue('new-session-claude-model-select', prefs.claude_model)) {
    if (prefs.claude_model === '__custom__') {
      const input = document.getElementById('new-session-claude-model');
      if (input) input.value = text(prefs.claude_model_custom);
    }
    updateNewSessionClaudeCustomModelRow();
  }
  restoreNewSessionSelectValue('new-session-claude-effort', prefs.claude_effort);
  if (restoreNewSessionSelectValue('new-session-kimi-model-select', prefs.kimi_model)) {
    if (prefs.kimi_model === '__custom__') {
      const input = document.getElementById('new-session-kimi-model');
      if (input) input.value = text(prefs.kimi_model_custom);
    }
    updateNewSessionKimiCustomModelRow();
  }
  restoreNewSessionSelectValue('new-session-kimi-thinking', prefs.kimi_thinking);
  const piModel = document.getElementById('new-session-pi-model');
  if (piModel) piModel.value = text(prefs.pi_model);
  restoreNewSessionSelectValue('new-session-pi-thinking', prefs.pi_thinking);
  newSessionAgentPrefsApplied = true;
  // Sync the fold/enabled state now for a restored external backend. A
  // render is only safe once the effective agent is known-external —
  // before the boot settings fetch resolves the configured default
  // backend, rendering under agent "" / "internal" would clear restored
  // model fields that ride on that default. Those cases stay untouched
  // here and the settings-load render resolves them (its populate paths
  // preserve still-valid values). A fresh browser with no saved prefs
  // never reaches this, keeping first-load behavior unchanged.
  if (externalAgentApplied) renderNewSessionAgentControls();
}

function normalizeContextArchiveMode(mode) {
  return ['summary', 'exact', 'off'].includes(mode) ? mode : 'summary';
}

function normalizeContextArchiveModeOptional(mode) {
  const v = String(mode || '').trim();
  return ['summary', 'exact', 'off'].includes(v) ? v : '';
}

function normalizeCodexSandbox(mode) {
  const v = String(mode || '').trim();
  return ['workspace-write', 'danger-full-access', 'read-only'].includes(v) ? v : 'workspace-write';
}

function normalizeCodexSandboxOptional(mode) {
  const v = String(mode || '').trim();
  return ['workspace-write', 'danger-full-access', 'read-only'].includes(v) ? v : '';
}

function normalizeCodexApprovalPolicy(policy) {
  const v = String(policy || '').trim();
  return ['on-request', 'never', 'untrusted'].includes(v) ? v : 'on-request';
}

function normalizeCodexApprovalPolicyOptional(policy) {
  const v = String(policy || '').trim();
  return ['on-request', 'never', 'untrusted'].includes(v) ? v : '';
}

function normalizeCodexServiceTier(tier) {
  const v = String(tier || '').trim().toLowerCase();
  if (!v || v === 'inherit' || v === 'default' || v === 'auto' || v === 'codex') return '';
  if (v === 'fast' || v === 'priority') return 'priority';
  if (['standard', 'normal', 'none', 'off', 'clear', 'disabled', 'false', '0'].includes(v)) return 'standard';
  if (v === 'flex') return 'flex';
  return v;
}

function codexServiceTierIsFast(tier) {
  return normalizeCodexServiceTier(tier) === 'priority';
}

function resetNewSessionCodexFastModeToDefault() {
  newSessionCodexFastModeTouched = false;
  newSessionCodexFastMode = codexServiceTierIsFast(newSessionCodexDefaultServiceTier);
}

function onNewSessionClaudeAuthModeChange() {
  newSessionClaudeAuthModeTouched = true;
}
window.onNewSessionClaudeAuthModeChange = onNewSessionClaudeAuthModeChange;

function setClaudeAuthModeDefaults(settings) {
  const select = document.getElementById('new-session-claude-auth-mode');
  const previous = select?.value;
  claudeAuthModes = Array.isArray(settings.claude_auth_modes)
    ? [...new Set(settings.claude_auth_modes.map(mode => String(mode || '').trim()).filter(Boolean))]
    : [];
  newSessionClaudeAuthMode = String(settings.claude_auth_mode || '').trim() || 'subscription';
  populateClaudeAuthModeSelect(select,
    newSessionClaudeAuthModeTouched && claudeAuthModes.includes(previous)
      ? previous : newSessionClaudeAuthMode);
  // Settings refreshes must preserve an open form's unsaved choice.
  if (sessionConfigEditing?.source === 'claude-code' && !sessionConfigSavePending) {
    const editingSelect = document.getElementById('session-config-claude-auth-mode');
    const draft = selectedClaudeAuthMode(editingSelect);
    const changed = sessionConfigClaudeBillingChanged(draft);
    if (sessionConfigEditing.claudeAuthModeInherited) {
      sessionConfigEditing.claudeAuthMode = newSessionClaudeAuthMode;
    }
    populateClaudeAuthModeSelect(editingSelect,
      changed ? draft : (sessionConfigEditing.claudeAuthModeInherited ? '' : sessionConfigEditing.claudeAuthMode),
      { inherit: sessionConfigEditing.claudeAuthModeInherited });
    onSessionConfigClaudeAuthModeChange();
  }
}

function setNewSessionAgentDefaults(settings) {
  setClaudeAuthModeDefaults(settings);
  newSessionAgentCommands = {
    codex: settings.codex_command || 'codex',
    'claude-code': settings.claude_command || 'claude',
    kimi: settings.kimi_command || 'kimi',
    pi: settings.pi_command || 'pi',
    agy: settings.agy_command || 'agy',
  };
  newSessionCodexManagedContext =
    settings.codex_managed_context === 'managed' ? 'managed' : 'vanilla';
  newSessionCodexContextArchive = normalizeContextArchiveMode(settings.codex_context_archive || 'summary');
  newSessionCodexSandbox = normalizeCodexSandbox(settings.codex_sandbox || 'workspace-write');
  newSessionCodexApprovalPolicy = normalizeCodexApprovalPolicy(settings.codex_approval_policy || 'on-request');
  newSessionCodexDefaultServiceTier = normalizeCodexServiceTier(settings.codex_service_tier || '');
  newSessionCodexGlobalModel = String(settings.codex_model || '').trim();
  newSessionCodexGlobalReasoningEffort = String(settings.codex_reasoning_effort || '').trim();
  newSessionKimiGlobalModel = String(settings.kimi_model || '').trim();
  newSessionKimiGlobalThinking = String(settings.kimi_thinking || '').trim();
  newSessionKimiGlobalPermissionMode = String(settings.kimi_permission_mode || 'manual').trim() || 'manual';
  newSessionKimiGlobalPlanMode = !!settings.kimi_plan_mode;
  newSessionKimiGlobalSwarmMode = !!settings.kimi_swarm_mode;
  newSessionKimiGlobalAllowedTools = kimiAllowedToolsFromSettings(settings);
  newSessionAgyGlobalModel = String(settings.agy_model || '').trim();
  newSessionPiGlobalModel = String(settings.pi_model || '').trim();
  newSessionPiGlobalThinking = String(settings.pi_thinking || '').trim();
  newSessionPiGlobalAllowedTools = piAllowedToolsFromSettings(settings);
  const configuredCatalog = Array.isArray(settings.codex_models)
    ? settings.codex_models
      .map(entry => ({
        id: String(entry?.id || '').trim(),
        display_name: String(entry?.display_name || entry?.id || '').trim(),
        default_reasoning_effort: String(entry?.default_reasoning_effort || '').trim(),
        reasoning_efforts: Array.isArray(entry?.reasoning_efforts)
          ? entry.reasoning_efforts.map(value => String(value || '').trim()).filter(Boolean)
          : [],
      }))
      .filter(entry => entry.id)
    : [];
  if (configuredCatalog.length) newSessionCodexModelCatalog = configuredCatalog;
  const configuredEfforts = Array.isArray(settings.codex_reasoning_efforts)
    ? settings.codex_reasoning_efforts.map(value => String(value || '').trim()).filter(Boolean)
    : [];
  if (configuredEfforts.length) newSessionCodexReasoningEfforts = configuredEfforts;
  populateControlCodexReasoningEfforts();
  populateNewSessionCodexModelSelect();
  populateNewSessionKimiModelSelect();
  newSessionCodexLaunchDefaultsLoaded = true;
  if (!newSessionCodexFastModeTouched) {
    newSessionCodexFastMode = codexServiceTierIsFast(newSessionCodexDefaultServiceTier);
  }
  renderNewSessionAgentControls();
}

function commandDefaultForNewSessionAgent(agentId) {
  return newSessionAgentCommands[agentId] || ({
    codex: 'codex',
    'claude-code': 'claude',
    kimi: 'kimi',
    pi: 'pi',
    agy: 'agy',
  }[agentId] || '');
}

function effectiveNewSessionAgentId() {
  const select = document.getElementById('new-session-agent');
  const raw = select?.value || '';
  if (raw === 'internal') return 'internal';
  return normalizeAgentId(raw) || newSessionConfiguredAgent || '';
}

function renderNewSessionAgentControls(options = {}) {
  const select = document.getElementById('new-session-agent');
  const commandInput = document.getElementById('new-session-agent-command');
  const browseBtn = document.getElementById('new-session-agent-command-browse');
  const codexModelSel = document.getElementById('new-session-codex-model-select');
  const codexModelInp = document.getElementById('new-session-codex-model');
  const codexReasoningSel = document.getElementById('new-session-codex-reasoning-effort');
  const sandboxSel = document.getElementById('new-session-codex-sandbox');
  const approvalSel = document.getElementById('new-session-codex-approval-policy');
  const managedContextSel = document.getElementById('new-session-codex-managed-context');
  const contextArchiveSel = document.getElementById('new-session-codex-context-archive');
  const fastToggle = document.getElementById('new-session-codex-fast');
  const fastWrap = document.getElementById('new-session-codex-fast-wrap');
  const managedContextNote = document.getElementById('new-session-managed-context-note');
  if (!select || !commandInput) return;

  // Grey out backends whose CLI is missing on the daemon host; kick the
  // probe on first render and re-apply when it lands.
  if (Array.isArray(externalAgentAvailability)) {
    applyExternalAgentAvailabilityToNewSessionPicker();
  } else {
    refreshExternalAgentAvailability();
  }

  const currentOption = select.querySelector('option[value=""]');
  if (currentOption) {
    currentOption.textContent = newSessionConfiguredAgent
      ? `Current setting (${prettyAgentName(newSessionConfiguredAgent)})`
      : 'Current setting (internal agent)';
  }

  const selectedAgent = normalizeAgentId(select.value);
  const effectiveAgent = effectiveNewSessionAgentId();
  const hasExternalAgent = !!selectedAgent;
  const isExternalEffective = !!normalizeAgentId(effectiveAgent);
  // The external-options fold follows the backend choice: visible and open
  // while an external agent is selected (or is the configured default),
  // hidden for the internal agent. Only options for the effective external
  // agent (plus the shared binary picker) are shown.
  const externalFold = document.getElementById('new-session-external-fold');
  if (externalFold) {
    externalFold.classList.toggle('hidden', !isExternalEffective);
    // Keep a manual collapse through availability and settings refreshes.
    if (externalFold.dataset.agent !== effectiveAgent) {
      externalFold.dataset.agent = effectiveAgent;
      externalFold.open = isExternalEffective;
      externalFold.querySelector('summary').textContent = isExternalEffective
        ? prettyAgentName(effectiveAgent) + ' options' : 'External agent options';
    }
    externalFold.querySelectorAll('[data-external-agent]').forEach((el) => {
      el.classList.toggle('hidden', el.dataset.externalAgent !== effectiveAgent);
    });
  }
  // Execution shape (auto / orchestrate / direct) only applies to the
  // internal agent — external CLIs run their own loops.
  const executionSel = document.getElementById('new-session-execution');
  if (executionSel) {
    executionSel.disabled = isExternalEffective;
    if (isExternalEffective) executionSel.value = '';
    document.getElementById('new-session-execution-wrap')?.classList.toggle('hidden', isExternalEffective);
  }
  commandInput.disabled = !hasExternalAgent;
  if (browseBtn) browseBtn.disabled = !hasExternalAgent;
  commandInput.placeholder = isExternalEffective
    ? commandDefaultForNewSessionAgent(effectiveAgent)
    : 'Select an external agent';
  commandInput.title = isExternalEffective && !hasExternalAgent
    ? 'Select the agent directly to override its binary path.' : '';
  if (!hasExternalAgent || options.replaceCommand) {
    commandInput.value = '';
  }
  const agyModelInput = document.getElementById('new-session-agy-model');
  if (agyModelInput) {
    agyModelInput.disabled = effectiveAgent !== 'agy';
    if (agyModelInput.disabled) agyModelInput.value = '';
    agyModelInput.placeholder = newSessionAgyGlobalModel || 'Account default';
  }
  const claudeModelSel = document.getElementById('new-session-claude-model-select');
  const claudeModelInp = document.getElementById('new-session-claude-model');
  const claudeModeSel = document.getElementById('new-session-claude-permission-mode');
  const claudeEffortSel = document.getElementById('new-session-claude-effort');
  const kimiModelSel = document.getElementById('new-session-kimi-model-select');
  const kimiModelInp = document.getElementById('new-session-kimi-model');
  const kimiThinkingSel = document.getElementById('new-session-kimi-thinking');
  const kimiPermissionSel = document.getElementById('new-session-kimi-permission-mode');
  const kimiPlanToggle = document.getElementById('new-session-kimi-plan-mode');
  const kimiSwarmToggle = document.getElementById('new-session-kimi-swarm-mode');
  const kimiToolsModeSel = document.getElementById('new-session-kimi-tools-mode');
  const kimiToolsInput = document.getElementById('new-session-kimi-allowed-tools');
  const piModelInput = document.getElementById('new-session-pi-model');
  const piThinkingSelect = document.getElementById('new-session-pi-thinking');
  const piToolsModeSelect = document.getElementById('new-session-pi-tools-mode');
  const piToolsInput = document.getElementById('new-session-pi-allowed-tools');
  const appliesToClaude = effectiveAgent === 'claude-code';
  const appliesToCodex = effectiveAgent === 'codex';
  const appliesToKimi = effectiveAgent === 'kimi';
  const appliesToPi = effectiveAgent === 'pi';
  document.getElementById('new-session-claude-auth-mode-wrap')?.classList.toggle('hidden', !appliesToClaude);
  const claudeBilling = document.getElementById('new-session-claude-auth-mode');
  if (claudeBilling) claudeBilling.disabled = !appliesToClaude || !claudeAuthModes.length;
  if (codexModelSel) {
    codexModelSel.disabled = !appliesToCodex;
    if (!appliesToCodex) codexModelSel.value = '';
  }
  if (codexModelInp) {
    if (!appliesToCodex) codexModelInp.value = '';
  }
  updateNewSessionCodexCustomModelRow();
  if (codexReasoningSel) {
    codexReasoningSel.disabled = !appliesToCodex;
    if (!appliesToCodex) codexReasoningSel.value = '';
  }
  if (claudeModelSel) {
    claudeModelSel.disabled = !appliesToClaude;
    if (!appliesToClaude) claudeModelSel.value = '';
  }
  if (claudeModelInp) {
    claudeModelInp.disabled = !appliesToClaude;
    if (!appliesToClaude) claudeModelInp.value = '';
  }
  updateNewSessionClaudeCustomModelRow();
  if (claudeModeSel) {
    claudeModeSel.disabled = !appliesToClaude;
    if (!appliesToClaude) claudeModeSel.value = '';
  }
  if (claudeEffortSel) {
    claudeEffortSel.disabled = !appliesToClaude;
    if (!appliesToClaude) claudeEffortSel.value = '';
  }
  if (kimiModelSel) {
    kimiModelSel.disabled = !appliesToKimi;
    if (!appliesToKimi) kimiModelSel.value = '';
  }
  if (kimiModelInp && !appliesToKimi) kimiModelInp.value = '';
  updateNewSessionKimiCustomModelRow();
  if (kimiThinkingSel) {
    kimiThinkingSel.disabled = !appliesToKimi;
    if (!appliesToKimi) kimiThinkingSel.value = '';
  }
  if (kimiPermissionSel) {
    kimiPermissionSel.disabled = !appliesToKimi;
    if (!appliesToKimi) kimiPermissionSel.value = '';
  }
  if (kimiPlanToggle) {
    kimiPlanToggle.disabled = !appliesToKimi;
    kimiPlanToggle.checked = appliesToKimi && !!newSessionKimiGlobalPlanMode;
  }
  if (kimiSwarmToggle) {
    kimiSwarmToggle.disabled = !appliesToKimi;
    kimiSwarmToggle.checked = appliesToKimi && !!newSessionKimiGlobalSwarmMode;
  }
  if (kimiToolsModeSel) {
    kimiToolsModeSel.disabled = !appliesToKimi;
    if (!appliesToKimi) kimiToolsModeSel.value = 'inherit';
  }
  if (kimiToolsInput) {
    const mode = kimiToolsModeSel?.value || 'inherit';
    kimiToolsInput.disabled = !appliesToKimi || mode !== 'exact';
    if (!appliesToKimi) kimiToolsInput.value = '';
    const globalTools = newSessionKimiGlobalAllowedTools;
    kimiToolsInput.placeholder = globalTools === null
      ? 'Global: Kimi profile default'
      : (globalTools.length
        ? `Global: ${globalTools.join(', ')}`
        : 'Global: no optional tools');
  }
  if (piModelInput) {
    piModelInput.disabled = !appliesToPi;
    if (!appliesToPi) piModelInput.value = '';
    piModelInput.placeholder = newSessionPiGlobalModel
      ? `Global: ${newSessionPiGlobalModel}`
      : 'Global setting, or provider/model';
  }
  if (piThinkingSelect) {
    piThinkingSelect.disabled = !appliesToPi;
    if (!appliesToPi) piThinkingSelect.value = '';
  }
  if (piToolsModeSelect) {
    piToolsModeSelect.disabled = !appliesToPi;
    if (!appliesToPi) piToolsModeSelect.value = 'inherit';
  }
  if (piToolsInput) {
    const mode = piToolsModeSelect?.value || 'inherit';
    piToolsInput.disabled = !appliesToPi || mode !== 'exact';
    if (!appliesToPi) piToolsInput.value = '';
    piToolsInput.placeholder = newSessionPiGlobalAllowedTools === null
      ? 'Global: Pi profile defaults'
      : (newSessionPiGlobalAllowedTools.length
        ? `Global: ${newSessionPiGlobalAllowedTools.join(', ')}`
        : 'Global: no tools');
  }
  if (managedContextSel) {
    managedContextSel.disabled = !appliesToCodex;
    managedContextSel.value = newSessionCodexManagedContext;
  }
  if (sandboxSel) {
    sandboxSel.disabled = !appliesToCodex;
    sandboxSel.value = normalizeCodexSandbox(newSessionCodexSandbox);
  }
  if (approvalSel) {
    approvalSel.disabled = !appliesToCodex;
    approvalSel.value = normalizeCodexApprovalPolicy(newSessionCodexApprovalPolicy);
  }
  if (contextArchiveSel) {
    contextArchiveSel.disabled = !appliesToCodex;
    contextArchiveSel.value = normalizeContextArchiveMode(newSessionCodexContextArchive);
  }
  if (fastToggle) {
    fastToggle.disabled = !appliesToCodex;
    fastToggle.checked = appliesToCodex && !!newSessionCodexFastMode;
    if (fastWrap) {
      fastWrap.classList.toggle('disabled', !appliesToCodex);
      fastWrap.classList.toggle('active', appliesToCodex && !!newSessionCodexFastMode);
      const defaultFast = codexServiceTierIsFast(newSessionCodexDefaultServiceTier);
      fastWrap.title = appliesToCodex
        ? (defaultFast
          ? 'Global default is Fast; uncheck to force this new session to normal'
          : 'Start the new Codex session with Fast service tier')
        : 'Fast service tier applies to Codex sessions';
    }
  }
  if (managedContextNote) {
    const mode = managedContextSel?.value || newSessionCodexManagedContext;
    managedContextNote.classList.toggle('warn', appliesToCodex && mode === 'managed');
    managedContextNote.textContent = appliesToCodex && mode === 'managed'
      ? 'Managed requires a patched Codex binary with the managed app-server protocol.'
      : '';
  }
  updateNewSessionFuelBanner();
}

function setNewSessionStartButtonPending(pending) {
  const btn = document.getElementById('new-session-start-btn');
  if (!btn) return;
  btn.disabled = !!pending;
  btn.classList.toggle('pending', !!pending);
  btn.textContent = pending ? 'Spawning...' : 'Start session';
  if (!pending) updateNewSessionFuelBanner();
}

// ── Unfueled preflight ──
// The status frame's aggregate `fueled` flag (presence-level, no settings
// permission needed) gates internal launches before they spawn a session
// that can only die with "No API key found". Strict === false: an unknown
// state (no status frame yet, older daemon) never blocks.

// Layered like refreshUnfueledEmptyState: the status frame's aggregate
// wins when present; otherwise a one-shot HTTP key-status probe fills in
// (the control transport may not be connected yet — or ever, for some
// bindings). Unknown never blocks.
let daemonUnfueledCached = null;
let daemonFuelProbeInFlight = false;
// ui-v2 fueled-banner detail: which providers the key-status probe saw.
// null = never probed; [] = probed and none (or probe failed — generic
// copy, no re-hammering).
let daemonFuelProviders = null;

function daemonInternalUnfueled() {
  const status = dashboardControlTransport?.lastStatus;
  if (status && typeof status.fueled === 'boolean') return status.fueled === false;
  return daemonUnfueledCached === true;
}

function refreshFuelStateForBanner() {
  const status = dashboardControlTransport?.lastStatus;
  // The green Fueled banner names the fueled providers, so the one-shot
  // probe also runs when the status frame already answered the boolean.
  const wantProviders = daemonFuelProviders === null;
  if (status && typeof status.fueled === 'boolean' && !wantProviders) return;
  if ((daemonUnfueledCached !== null && !wantProviders) || daemonFuelProbeInFlight) return;
  if (typeof fetchApiKeyStatus !== 'function') return;
  daemonFuelProbeInFlight = true;
  fetchApiKeyStatus()
    .then(d => {
      if (d && !d.error) {
        if (daemonUnfueledCached === null) daemonUnfueledCached = !(d.openai || d.anthropic || d.gemini);
        daemonFuelProviders = [
          d.anthropic ? 'Anthropic' : '',
          d.openai ? 'OpenAI' : '',
          d.gemini ? 'Gemini' : '',
        ].filter(Boolean);
      } else if (daemonFuelProviders === null) {
        daemonFuelProviders = [];
      }
    })
    .catch(() => { if (daemonFuelProviders === null) daemonFuelProviders = []; })
    .finally(() => {
      daemonFuelProbeInFlight = false;
      updateNewSessionFuelBanner();
    });
}

function newSessionAddKeysAction() {
  return { label: 'Add API keys', onClick: () => focusSettingsApiKeys() };
}

function newSessionSigninAction() {
  return { label: 'Agent accounts', onClick: () => focusSettingsAgentSignin() };
}

// The unfueled remediations, as peers (the Activity empty state's pair):
// add a provider API key, or sign an external agent into its subscription
// account in Settings.
function newSessionUnfueledActions() {
  return [newSessionAddKeysAction(), newSessionSigninAction()];
}

// Leads with the immediate fix (the paired newSessionAddKeysAction deep
// link lands on that card); .env and vault leases stay as secondary paths.
const NEW_SESSION_UNFUELED_MESSAGE =
  'Add an API key for the built-in agent, grant a vault lease or select a coding agent with its own account.';

// ── Projectless preflight ──
// A daemon launched outside any project reports project_root: null and has
// no default project — a session cannot start without one. Mirrors the
// unfueled preflight: known-projectless blocks submit with a pointer at the
// Project field; unknown (fetch failed, older daemon) never blocks — the
// daemon's structured no_project failure is the backstop.
let daemonProjectless = null; // null = unknown

const NEW_SESSION_NO_PROJECT_MESSAGE =
  'This daemon has no project open. Pick a project directory in the Project field to start a session.';

function newSessionPickProjectAction() {
  return {
    label: 'Pick project',
    onClick: () => {
      const input = document.getElementById('new-session-project-root');
      input?.focus();
      input?.scrollIntoView?.({ block: 'center' });
    },
  };
}

// Shared submit guard (Sessions pane + Station launch): true = blocked.
function newSessionProjectlessBlocked(requestedProjectRoot) {
  if (requestedProjectRoot || daemonProjectless !== true) return false;
  setNewSessionSpawnNotice('error', NEW_SESSION_NO_PROJECT_MESSAGE, newSessionPickProjectAction());
  return true;
}

// A no_project SessionEnded can only come from a failed create (no session
// ever starts under it), so one arriving while a spawn is pending is ours:
// fail the pending notice with the structured class instead of leaving it
// to the timeout or prose-matched log entries.
function maybeFailPendingNewSessionSpawnNoProject(errorKind) {
  if (errorKind !== 'no_project' || !newSessionSpawnPending) return false;
  clearNewSessionSpawnTimers();
  clearNewSessionSpawnRecent();
  newSessionSpawnPending = false;
  newSessionSpawnTask = '';
  newSessionSpawnName = '';
  setNewSessionStartButtonPending(false);
  setNewSessionSpawnNotice('error', NEW_SESSION_NO_PROJECT_MESSAGE, newSessionPickProjectAction());
  showControlToast('error', NEW_SESSION_NO_PROJECT_MESSAGE);
  return true;
}

// QA readback (window.qa convention): the preflight inputs the
// validate-dashboard harness asserts on — module scope hides them.
// Probe functions stay cheap and side-effect-free.
window.qa = Object.assign(window.qa || {}, {
  sessionsFuel: () => ({
    fueled: dashboardControlTransport?.lastStatus?.fueled ?? null,
    haveStatus: !!dashboardControlTransport?.lastStatus,
    unfueledCached: daemonUnfueledCached,
    projectless: daemonProjectless,
    effectiveAgent: effectiveNewSessionAgentId(),
    configuredAgent: newSessionConfiguredAgent || '',
    bannerHidden: !!document.getElementById('new-session-unfueled-banner')?.classList.contains('hidden'),
    startDisabled: !!document.getElementById('new-session-start-btn')?.disabled,
  }),
  newSessionAgentPrefs: () => ({
    saved: loadNewSessionAgentPrefs(),
    applied: newSessionAgentPrefsApplied,
    agent: document.getElementById('new-session-agent')?.value ?? null,
  }),

});

// ── ui-v2 execution segmented control (design overhaul) ──
// The reference's Auto / Orchestrate / Direct segmented choice with a
// per-choice note (execInfo copy, verbatim — it matches the current
// semantics). The v1 <select id="new-session-execution"> stays the source
// of truth (startNewSession reads it; updateNewSessionAgentFields drives
// its disabled state) — the segments only proxy value + disabled, and the
// select is hidden by ui2-sessions.css under the flag. v1 DOM untouched.
const UI2_EXEC_CHOICES = [
  { value: '', label: 'Auto', note: 'The task-size heuristic decides between a single agent and supervised sub-agents.' },
  { value: 'orchestrate', label: 'Orchestrate', note: 'Delegates the task to supervised sub-agents working in isolated git worktrees.' },
  { value: 'direct', label: 'Direct', note: 'A single agent handles the whole task — no delegation.' },
];
let ui2ExecSegEl = null;
let ui2ExecNoteEl = null;

function ui2SyncExecSeg() {
  if (!ui2ExecSegEl) return;
  const sel = document.getElementById('new-session-execution');
  if (!sel) return;
  const value = sel.value || '';
  const disabled = !!sel.disabled;
  ui2ExecSegEl.parentElement.classList.toggle('hidden', disabled);
  for (const btn of ui2ExecSegEl.querySelectorAll('button[data-exec]')) {
    const active = (btn.dataset.exec || '') === value;
    btn.classList.toggle('is-accent', active && !disabled);
    btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    btn.disabled = disabled;
  }
  if (ui2ExecNoteEl) {
    const choice = UI2_EXEC_CHOICES.find(c => c.value === value) || UI2_EXEC_CHOICES[0];
    ui2ExecNoteEl.textContent = choice.note;
  }
}

{
  const wrap = document.getElementById('new-session-execution-wrap');
  if (wrap && wrap.parentElement) {
    const field = document.createElement('div');
    field.className = 'sessions-new-session-field ui2-exec-field';
    const label = document.createElement('span');
    label.className = 'ui2-exec-label';
    label.textContent = 'Execution';
    const seg = document.createElement('div');
    seg.className = 'ui2-seg ui2-exec-seg';
    seg.setAttribute('role', 'group');
    seg.setAttribute('aria-label', 'Execution shape');
    for (const choice of UI2_EXEC_CHOICES) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.dataset.exec = choice.value;
      btn.textContent = choice.label;
      btn.title = choice.note;
      btn.addEventListener('click', () => {
        const sel = document.getElementById('new-session-execution');
        if (!sel || sel.disabled) return;
        sel.value = choice.value;
        sel.dispatchEvent(new Event('change', { bubbles: true }));
        ui2SyncExecSeg();
      });
      seg.appendChild(btn);
    }
    const note = document.createElement('div');
    note.className = 'sessions-agent-note ui2-exec-note';
    field.append(label, seg, note);
    ui2ExecSegEl = seg;
    ui2ExecNoteEl = note;
    wrap.after(field);
    document.getElementById('new-session-execution')?.addEventListener('change', ui2SyncExecSeg);
    ui2SyncExecSeg();
  }
}

function updateNewSessionFuelBanner() {
  const banner = document.getElementById('new-session-unfueled-banner');
  if (!banner) return;
  refreshFuelStateForBanner();
  const effective = effectiveNewSessionAgentId();
  const internalSelected = effective === 'internal' || !effective;
  const show = internalSelected && daemonInternalUnfueled();
  banner.classList.toggle('hidden', !show);
  const btn = document.getElementById('new-session-start-btn');
  if (btn && !newSessionSpawnPending) {
    btn.disabled = show;
    btn.title = show ? 'Internal sessions need an API key or a vault credential lease' : '';
  }

  // The design's green happy-path banner. Shown exclusively when fuel is
  // positively known (status frame `fueled === true` or the key probe
  // found a provider) — an unknown state shows neither banner, never a
  // claimed one.
  const fueledBanner = document.getElementById('new-session-fueled-banner');
  if (fueledBanner) {
    const status = dashboardControlTransport?.lastStatus;
    const knownFueled = (status && status.fueled === true) || daemonUnfueledCached === false;
    const showFueled = internalSelected && !show && knownFueled;
    fueledBanner.classList.toggle('hidden', !showFueled);
    if (showFueled) {
      const textEl = document.getElementById('new-session-fueled-text');
      const names = Array.isArray(daemonFuelProviders) && daemonFuelProviders.length > 0
        ? daemonFuelProviders.join(' + ')
        : '';
      if (textEl) {
        // Provider names here are PROVIDER-KEY fuel (Anthropic / OpenAI /
        // Gemini from api_key_status) — say "API key", never bare names:
        // this banner sits under the Agent picker, and "Fueled — Gemini
        // credentials" read as an installed Gemini AGENT on the 2026-08-07
        // wrapper e2e (the Gemini CLI backend was retired 2026-07-03).
        // Agents render only from the /api/external-agents catalog.
        textEl.textContent = names
          ? `Built-in agent ready with ${names}.`
          : 'Built-in agent ready.';
      }
    }
  }
  ui2SyncExecSeg();
}

function setNewSessionSpawnNotice(kind, text, action) {
  const notice = document.getElementById('new-session-spawn-notice');
  const textEl = document.getElementById('new-session-spawn-text');
  if (!notice || !textEl) return;
  const hasText = !!String(text || '').trim();
  const noticeKind = ['ok', 'warn', 'error'].includes(kind) ? kind : 'pending';
  notice.className = `sessions-spawn-notice ${noticeKind}` + (hasText ? '' : ' hidden');
  textEl.textContent = text || '';
  notice.title = text || '';
  // `action` is one {label, onClick} or an array of peers (the unfueled
  // class pairs Add API keys with Sign in an agent). Buttons are rebuilt
  // per notice — updates are event-driven, never per-frame.
  const actions = hasText ? [action].flat().filter(Boolean) : [];
  notice.querySelectorAll('.sessions-spawn-action').forEach(btn => btn.remove());
  actions.forEach((entry, index) => {
    const actionBtn = document.createElement('button');
    actionBtn.id = index === 0 ? 'new-session-spawn-action' : `new-session-spawn-action-${index + 1}`;
    actionBtn.type = 'button';
    actionBtn.className = 'sessions-spawn-action';
    actionBtn.textContent = entry.label;
    actionBtn.onclick = entry.onClick;
    notice.appendChild(actionBtn);
  });
  stationScheduleUpdate();
}

function clearNewSessionSpawnTimers() {
  if (newSessionSpawnTimeout) clearTimeout(newSessionSpawnTimeout);
  if (newSessionSpawnClearTimeout) clearTimeout(newSessionSpawnClearTimeout);
  newSessionSpawnTimeout = null;
  newSessionSpawnClearTimeout = null;
}

function clearNewSessionSpawnRecent() {
  if (newSessionSpawnRecentTimeout) clearTimeout(newSessionSpawnRecentTimeout);
  newSessionSpawnRecent = null;
  newSessionSpawnRecentTimeout = null;
}

function rememberNewSessionSpawnRecent(sessionId, task) {
  clearNewSessionSpawnRecent();
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  newSessionSpawnRecent = {
    sessionId: sid,
    task: String(task || '').trim(),
    expiresAt: Date.now() + NEW_SESSION_LAUNCH_FAILURE_GRACE_MS,
  };
  newSessionSpawnRecentTimeout = setTimeout(() => {
    newSessionSpawnRecent = null;
    newSessionSpawnRecentTimeout = null;
  }, NEW_SESSION_LAUNCH_FAILURE_GRACE_MS);
}

function isNewSessionLaunchFailureReason(reason) {
  const text = String(reason || '').toLowerCase();
  return text.includes('error') || text.includes('failed') || text.includes('failure');
}

function formatNewSessionLaunchFailureReason(reason) {
  const text = String(reason || '').trim();
  if (!text) return 'Session failed shortly after it started.';
  return `Session failed: ${text.replace(/^error:\s*/i, '')}`;
}

function maybeFailRecentNewSessionSpawn(sessionId, reason, errorKind) {
  const sid = String(sessionId || '').trim();
  if (!sid || !newSessionSpawnRecent) return false;
  if (newSessionSpawnRecent.sessionId !== sid) return false;
  if (Date.now() > Number(newSessionSpawnRecent.expiresAt || 0)) {
    clearNewSessionSpawnRecent();
    return false;
  }
  if (!isNewSessionLaunchFailureReason(reason)) return false;

  const message = formatNewSessionLaunchFailureReason(reason);
  clearNewSessionSpawnTimers();
  clearNewSessionSpawnRecent();
  newSessionSpawnPending = false;
  newSessionSpawnTask = '';
  newSessionSpawnName = '';
  setNewSessionStartButtonPending(false);
  // Structured failure classes carry actions instead of prose-parsing.
  const action = errorKind === 'unfueled'
    ? newSessionUnfueledActions()
    : errorKind === 'no_project'
      ? newSessionPickProjectAction()
      : null;
  setNewSessionSpawnNotice('error', message, action);
  showControlToast('error', message);
  return true;
}

function beginNewSessionSpawnNotice(task, text, name = '') {
  clearNewSessionSpawnTimers();
  clearNewSessionSpawnRecent();
  newSessionSpawnPending = true;
  newSessionSpawnTask = String(task || '').trim();
  newSessionSpawnName = String(name || '').trim();
  setNewSessionStartButtonPending(true);
  setNewSessionSpawnNotice('pending', text || 'Spawning new session...');
  newSessionSpawnTimeout = setTimeout(() => {
    if (!newSessionSpawnPending) return;
    newSessionSpawnPending = false;
    newSessionSpawnTask = '';
    newSessionSpawnName = '';
    setNewSessionStartButtonPending(false);
    // Blame the transport when it is actually down — "check the Activity
    // log" is a dead end while no event lane exists to have delivered
    // anything to the daemon in the first place.
    const laneDown = typeof dashboardEventLaneUp === 'function' && !dashboardEventLaneUp();
    setNewSessionSpawnNotice('warn', laneDown
      ? 'No start confirmation — the dashboard has no live event connection (reconnecting), so the request may not have reached the daemon. Retry once the connection is back.'
      : 'No start confirmation yet. Check the Activity log before retrying.');
    showControlToast('info', laneDown
      ? 'No start confirmation — dashboard event connection is down.'
      : 'No new-session start confirmation yet.');
  }, NEW_SESSION_SPAWN_TIMEOUT_MS);
}

function updateNewSessionSpawnNotice(kind, text) {
  if (!newSessionSpawnPending) return;
  setNewSessionSpawnNotice(kind, text);
}

function failNewSessionSpawnNotice(text) {
  clearNewSessionSpawnTimers();
  clearNewSessionSpawnRecent();
  newSessionSpawnPending = false;
  newSessionSpawnTask = '';
  newSessionSpawnName = '';
  setNewSessionStartButtonPending(false);
  setNewSessionSpawnNotice('error', text || 'New session did not start.');
  showControlToast('error', text || 'New session did not start.');
}

function clearNewSessionDraftIfUnchanged(task, name) {
  const expectedTask = String(task || '').trim();
  const input = document.getElementById('new-session-input');
  if (input && expectedTask && input.value.trim() === expectedTask) {
    clearTaskTextarea(input);
  }
  const expectedName = String(name || '').trim();
  const nameInput = document.getElementById('new-session-name');
  if (nameInput && expectedName && nameInput.value.trim() === expectedName) {
    nameInput.value = '';
  }
}

function finishNewSessionSpawnNotice(sessionId, task) {
  if (!newSessionSpawnPending) return;
  const expectedTask = newSessionSpawnTask;
  const expectedName = newSessionSpawnName;
  const actualTask = String(task || '').trim();
  if (expectedTask && actualTask && expectedTask !== actualTask) return;
  clearNewSessionSpawnTimers();
  newSessionSpawnPending = false;
  newSessionSpawnTask = '';
  newSessionSpawnName = '';
  clearNewSessionDraftIfUnchanged(actualTask || expectedTask, expectedName);
  setNewSessionStartButtonPending(false);
  const shortId = sessionId ? ` (${shortSessionId(sessionId)})` : '';
  setNewSessionSpawnNotice('ok', `Session started${shortId}. Activity is ready.`);
  showControlToast('success', `Session started${shortId}`);
  rememberNewSessionSpawnRecent(sessionId, actualTask || expectedTask);
  newSessionSpawnClearTimeout = setTimeout(() => {
    setNewSessionSpawnNotice('', '');
    newSessionSpawnClearTimeout = null;
  }, 2500);
}

function maybeFailNewSessionSpawnFromLog(c) {
  if (!newSessionSpawnPending || !c) return;
  const level = String(c.level || '').toLowerCase();
  if (level !== 'error') return;
  const content = String(c.content || '').trim();
  if (!/^(Session create failed|Project load failed):/.test(content)) return;
  failNewSessionSpawnNotice(content);
}

async function loadNewSessionProjectRoot() {
  try {
    const d = await fetchProjectRoot();
    // project_root: null = projectless daemon (a rooted daemon always
    // reports a non-empty string). On fetch failure the flag stays
    // unknown and never blocks.
    daemonProjectless = !d.project_root;
    setNewSessionProjectRoot(d.project_root || '');
  } catch (e) {
    console.warn('Failed to load project root:', e);
  }
}

async function startNewSession() {
  const input = document.getElementById('new-session-input');
  if (!input) return;
  const task = input.value.trim();
  if (!task) return;
  if (newSessionSpawnPending) {
    showControlToast('info', 'A new session is already spawning.');
    return;
  }
  if (!app) {
    failNewSessionSpawnNotice('Dashboard is not connected to the server.');
    return;
  }
  const effectiveAgent = effectiveNewSessionAgentId();
  if ((effectiveAgent === 'internal' || !effectiveAgent) && daemonInternalUnfueled()) {
    // Belt-and-braces behind the banner: the fueled flag may have flipped
    // since the last render.
    updateNewSessionFuelBanner();
    setNewSessionSpawnNotice('error', NEW_SESSION_UNFUELED_MESSAGE, newSessionUnfueledActions());
    return;
  }

  const nameInput = document.getElementById('new-session-name');
  const sessionName = nameInput?.value.trim() || '';
  const direct = document.getElementById('direct-mode-toggle')?.checked || false;
  const attachments = pendingAttachments.map(a => a.frameId);
  const attachmentReceipt = pendingAttachments.slice();
  const requestedProjectRoot = document.getElementById('new-session-project-root')?.value.trim() || '';
  if (newSessionProjectlessBlocked(requestedProjectRoot)) return;
  beginNewSessionSpawnNotice(
    task,
    requestedProjectRoot ? 'Checking project directory...' : 'Spawning new session...',
    sessionName
  );

  let projectRoot = '';
  try {
    projectRoot = await ensureNewSessionProjectDirectory(requestedProjectRoot);
  } catch (e) {
    failNewSessionSpawnNotice(e?.message || 'Project directory check failed.');
    return;
  }
  if (requestedProjectRoot && !projectRoot) {
    failNewSessionSpawnNotice('Project directory needs attention before the session can start.');
    return;
  }

  const msg = { action: 'create_session', task: task };
  if (sessionName) msg.name = sessionName;
  if (projectRoot) msg.project_root = projectRoot;
  const agentValue = document.getElementById('new-session-agent')?.value || '';
  const selectedAgent = normalizeAgentId(agentValue);
  if (agentValue === 'internal') {
    msg.agent = 'internal';
  } else if (selectedAgent) {
    msg.agent = selectedAgent;
    const agentCommand = document.getElementById('new-session-agent-command')?.value.trim() || '';
    if (agentCommand) msg.agent_command = agentCommand;
  }
  if (effectiveNewSessionAgentId() === 'claude-code') {
    const authMode = selectedClaudeAuthMode(document.getElementById('new-session-claude-auth-mode'));
    if (authMode) msg.claude_auth_mode = authMode;
    const modelChoice = document.getElementById('new-session-claude-model-select')?.value || '';
    const model = modelChoice === '__custom__'
      ? (document.getElementById('new-session-claude-model')?.value.trim() || '')
      : modelChoice;
    if (model) msg.claude_model = model;
    const mode = document.getElementById('new-session-claude-permission-mode')?.value || '';
    if (mode) msg.claude_permission_mode = mode;
    const effort = document.getElementById('new-session-claude-effort')?.value || '';
    if (effort) msg.claude_effort = effort;
  }
  if (effectiveNewSessionAgentId() === 'codex') {
    const modelChoice = document.getElementById('new-session-codex-model-select')?.value || '';
    const model = modelChoice === '__custom__'
      ? (document.getElementById('new-session-codex-model')?.value.trim() || '')
      : modelChoice;
    if (model) msg.codex_model = model;
    const reasoningEffort = document.getElementById('new-session-codex-reasoning-effort')?.value || '';
    if (reasoningEffort) msg.codex_reasoning_effort = reasoningEffort;
    if (newSessionCodexLaunchDefaultsLoaded) {
      msg.codex_sandbox = normalizeCodexSandbox(
        document.getElementById('new-session-codex-sandbox')?.value || newSessionCodexSandbox
      );
      msg.codex_approval_policy = normalizeCodexApprovalPolicy(
        document.getElementById('new-session-codex-approval-policy')?.value || newSessionCodexApprovalPolicy
      );
      const mode = document.getElementById('new-session-codex-managed-context')?.value === 'managed'
        ? 'managed'
        : 'vanilla';
      msg.codex_managed_context = mode;
      const archiveMode = normalizeContextArchiveMode(
        document.getElementById('new-session-codex-context-archive')?.value || newSessionCodexContextArchive
      );
      msg.codex_context_archive = archiveMode;
      const fastChecked = !!document.getElementById('new-session-codex-fast')?.checked;
      if (fastChecked) {
        msg.codex_service_tier = 'priority';
      } else if (codexServiceTierIsFast(newSessionCodexDefaultServiceTier)) {
        msg.codex_service_tier = 'standard';
      }
    }
  }
  if (effectiveNewSessionAgentId() === 'kimi') {
    const modelChoice = document.getElementById('new-session-kimi-model-select')?.value || '';
    const model = modelChoice === '__custom__'
      ? (document.getElementById('new-session-kimi-model')?.value.trim() || '')
      : modelChoice;
    if (model) msg.kimi_model = model;
    const thinking = document.getElementById('new-session-kimi-thinking')?.value || '';
    if (thinking) msg.kimi_thinking = thinking;
    const permissionMode = document.getElementById('new-session-kimi-permission-mode')?.value || '';
    if (permissionMode) msg.kimi_permission_mode = permissionMode;
    msg.kimi_plan_mode = !!document.getElementById('new-session-kimi-plan-mode')?.checked;
    msg.kimi_swarm_mode = !!document.getElementById('new-session-kimi-swarm-mode')?.checked;
    const toolsMode = document.getElementById('new-session-kimi-tools-mode')?.value || 'inherit';
    if (toolsMode === 'exact') {
      const tools = normalizeKimiToolNames(
        document.getElementById('new-session-kimi-allowed-tools')?.value || '',
      );
      msg.kimi_allowed_tools = tools.length ? tools.join(',') : 'none';
    } else {
      msg.kimi_allowed_tools = toolsMode;
    }
  }
  if (effectiveNewSessionAgentId() === 'agy') {
    const model = document.getElementById('new-session-agy-model')?.value.trim();
    if (model) msg.agy_model = model;
  }
  if (effectiveNewSessionAgentId() === 'pi') {
    const model = document.getElementById('new-session-pi-model')?.value.trim() || '';
    if (model) msg.pi_model = model;
    const thinking = document.getElementById('new-session-pi-thinking')?.value || '';
    if (thinking) msg.pi_thinking = thinking;
    const toolsMode = document.getElementById('new-session-pi-tools-mode')?.value || 'inherit';
    if (toolsMode === 'exact') {
      const tools = normalizeKimiToolNames(
        document.getElementById('new-session-pi-allowed-tools')?.value || '',
      );
      msg.pi_allowed_tools = tools.length ? tools.join(',') : 'none';
    } else {
      msg.pi_allowed_tools = toolsMode;
    }
  }
  // Execution shape: an explicit per-launch choice beats the global Direct
  // toggle; Auto (or an external agent — the select is disabled and cleared
  // then) preserves the old behavior of the toggle forcing direct.
  const executionSel = document.getElementById('new-session-execution');
  const execution = executionSel && !executionSel.disabled ? executionSel.value : '';
  if (execution === 'orchestrate') {
    msg.orchestrate = true;
  } else if (execution === 'direct' || direct) {
    msg.direct = true;
  }
  // Worktree launch: the daemon validates/derives the branch, creates the
  // worktree off the project's HEAD, and roots the session inside it.
  if (document.getElementById('new-session-worktree')?.checked) {
    msg.worktree = true;
    const worktreeBranch = document.getElementById('new-session-worktree-branch')?.value.trim() || '';
    if (worktreeBranch) msg.worktree_branch = worktreeBranch;
  }
  if (attachments.length > 0) msg.attachments = attachments;

  try {
    const sent = dispatchSessionControlMsg(msg, {
      onError: err => failNewSessionSpawnNotice(err?.message || 'Failed to send new-session request.'),
    });
    if (!sent) throw new Error('Dashboard is not connected to the server.');
  } catch (e) {
    failNewSessionSpawnNotice(e?.message || 'Failed to send new-session request.');
    return;
  }

  // The request is on the wire: remember the submitted launch options as
  // the next visit's prefill (applyNewSessionAgentPrefs).
  saveNewSessionAgentPrefs();
  // The Antigravity pin belongs to this session only.
  if (msg.agy_model) document.getElementById('new-session-agy-model').value = '';

  updateNewSessionSpawnNotice('pending', 'Spawning new session...');
  showControlToast('info', 'Spawning new session...');
  resetNewSessionCodexFastModeToDefault();
  const kimiToolsMode = document.getElementById('new-session-kimi-tools-mode');
  const kimiToolsInput = document.getElementById('new-session-kimi-allowed-tools');
  if (kimiToolsMode) kimiToolsMode.value = 'inherit';
  if (kimiToolsInput) kimiToolsInput.value = '';
  renderNewSessionAgentControls();
  if (attachments.length > 0) {
    renderAttachmentReceipt(task, attachmentReceipt, 'Sent');
    clearPendingAttachments({ retainPreviewUrls: true });
  }
}
window.startNewSession = startNewSession;

// Reveal the optional branch-name input only while the worktree launch is
// requested; an untouched form stays exactly as before.
function onNewSessionWorktreeToggle() {
  const checked = !!document.getElementById('new-session-worktree')?.checked;
  document.getElementById('new-session-worktree-branch-row')?.classList.toggle('hidden', !checked);
}
window.onNewSessionWorktreeToggle = onNewSessionWorktreeToggle;

// Restore the last-used launch options once the initial (fallback-catalog)
// pickers above are populated. Runs at the end of this fragment's eval —
// after every `let` the render path reads is initialized — so a deep link
// to #sessions/new paints prefilled; the later settings/catalog loads
// preserve still-valid restored values through their own `previous`
// handling and validate away the rest.
applyNewSessionAgentPrefs();
