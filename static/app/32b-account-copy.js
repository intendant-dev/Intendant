// Destination-only import. Resolve neither filenames on the controller nor
// source accounts in the background. Only selected OAuth fields cross the
// browser boundary, even when the file contains unrelated MCP authorizations.
function selectedAgentLogin(input) {
  const fields = (value, keys) => Object.fromEntries(keys
    .filter(key => typeof value?.[key] === 'string' || typeof value?.[key] === 'number')
    .map(key => [key, value[key]]));
  const present = value => typeof value === 'string' && value.trim();
  if (present(input?.tokens?.access_token) && present(input.tokens.refresh_token)
      && input.OPENAI_API_KEY == null && (!input.auth_mode || input.auth_mode === 'chatgpt')) {
    const tokens = fields(input.tokens, ['access_token', 'refresh_token', 'account_id', 'id_token']);
    return { provider: 'codex', login: { ...fields(input, ['last_refresh']), tokens } };
  }
  const claude = input?.claudeAiOauth;
  if (present(claude?.accessToken) && present(claude.refreshToken)) {
    const login = fields(claude, ['accessToken', 'refreshToken', 'expiresAt', 'rateLimitTier', 'subscriptionType']);
    if (Array.isArray(claude.scopes) && claude.scopes.every(scope => typeof scope === 'string')) login.scopes = claude.scopes;
    return { provider: 'claude', login: { claudeAiOauth: login } };
  }
  if (present(input?.access_token) && present(input.refresh_token) && Number.isFinite(input.expires_at)) {
    return { provider: 'kimi', login: fields(input, ['access_token', 'refresh_token', 'expires_at', 'expires_in', 'token_type', 'scope']) };
  }
  return null;
}

function accountCopyOwner() {
  if (dashboardConnectModeEnabled() || hostedControlActive()) return false;
  if (!window.isSecureContext && !window.__intendantBackendTls) return false;
  const local = directDashboardTargetForDisplay();
  const principal = accessDashboardPrincipal();
  const role = principal?.role_id || local?.effective_role;
  return (role === 'role:root' || role === 'root') &&
    daemonApi.availability('api_agent_account_import').ok;
}

function renderAccountCopy() {
  const card = document.getElementById('account-copy');
  if (!card) return;
  const files = document.getElementById('account-copy-files');
  const choose = document.getElementById('account-copy-choose');
  const result = document.getElementById('account-copy-result');
  const review = document.getElementById('account-copy-review');
  const submit = document.getElementById('account-copy-confirm');
  const clear = document.getElementById('account-copy-clear');
  const destination = document.getElementById('account-copy-destination');
  card.hidden = !accountCopyOwner();
  destination.textContent = [selfHostLabel, location.host].filter(Boolean).join(' · ') || 'this computer';
  if (card.hidden) card.open = false;
  if (card.dataset.ready) return;
  card.dataset.ready = '1';
  // Keep file handles only while reviewing. Never put credentials into the
  // DOM, storage, URL, application logs or a model-visible transcript.
  let choices = [];
  let version = 0;
  let busy = false;
  function reset() {
    version++;
    choices = [];
    files.value = '';
    submit.hidden = clear.hidden = true;
    review.replaceChildren();
    result.textContent = '';
  }
  async function read(file) {
    if (!file || file.size > 30000 || !file.size) return null;
    try {
      const item = selectedAgentLogin(JSON.parse(await file.text()));
      // Standalone tokens are not distinguishable from other providers.
      if (item?.provider === 'kimi' && file.name !== 'kimi-code.json') return null;
      return item;
    } catch { return null; }
  }
  card.addEventListener('toggle', () => { if (!card.open && !busy) reset(); });
  clear.addEventListener('click', reset);
  choose.addEventListener('click', () => files.click());
  files.addEventListener('change', async () => {
    const selected = Array.from(files.files || []);
    files.value = '';
    if (!selected.length) return;
    const current = ++version;
    result.textContent = '';
    const additions = [];
    if (selected.length > 3) {
      result.textContent = 'Choose up to three login files, one per agent.';
      return;
    }
    for (const file of selected) {
      const item = await read(file);
      if (current !== version) return;
      if (!item || additions.some(c => c.provider === item.provider)) {
        result.textContent = 'Choose one supported OAuth login per agent. Your selection hasn’t changed.';
        return;
      }
      additions.push({ provider: item.provider, file });
    }
    // A file picker usually can't select items from several folders at once.
    choices = choices.filter(c => !additions.some(a => a.provider === c.provider)).concat(additions);
    review.replaceChildren();
    for (const choice of choices) {
      const row = document.createElement('div');
      row.textContent = AGENT_SIGNIN_PROVIDERS[choice.provider].label + ' · ' + choice.file.name;
      review.appendChild(row);
    }
    submit.hidden = clear.hidden = !choices.length;
  });
  submit.addEventListener('click', async () => {
    if (busy || !choices.length || !accountCopyOwner()) return;
    const batch = [...choices];
    const names = batch.map(c => AGENT_SIGNIN_PROVIDERS[c.provider].label).join(', ');
    const current = version;
    const accepted = await showDashboardConfirm({
      title: 'Copy accounts to ' + destination.textContent + '?',
      message: names + ' will be saved on this computer. Existing login files will be skipped.',
      warning: 'These copies include refresh tokens. Revoking computer access won’t sign them out. Refreshing either copy can require you to sign in again.',
      confirmLabel: 'Copy accounts',
    });
    if (current !== version || !accepted || busy || !accountCopyOwner()) return;
    busy = true;
    reset();
    choose.disabled = files.disabled = true;
    const report = [];
    try {
      for (const choice of batch) {
        const name = AGENT_SIGNIN_PROVIDERS[choice.provider].label;
        result.textContent = 'Copying ' + name + '…';
        const item = await read(choice.file);
        if (!accountCopyOwner() || item?.provider !== choice.provider) {
          report.push(name + ' · Selection or access changed. Select the file again.');
          continue;
        }
        try {
          const response = await daemonApi.request('api_agent_account_import', item);
          report.push(name + ' · ' + (response.ok && response.body?.saved ? 'Saved. Start a new session to use it.'
            : response.body?.error || 'Couldn’t save the login. Check this computer’s account.'));
        } catch {
          report.push(name + ' · Couldn’t verify the result. Check sign-in before retrying.');
        }
      }
      result.textContent = report.join('\n');
      refreshExternalAgentAvailability({ refresh: true });
      for (const {provider} of batch) agentSigninRefresh(provider, {force:true}).catch(() => {});
    } finally {
      busy = false;
      choose.disabled = files.disabled = false;
    }
  });
}
