// Owner-selected files only. Resolve neither filenames on the controller nor
// source accounts in the background. Only selected login fields cross the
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
  const pi = input?.openrouter;
  if (pi?.type === 'api_key' && typeof pi.key === 'string' && /^sk-or-[a-zA-Z0-9_-]+$/.test(pi.key)) {
    return {provider:'pi', login:{openrouter:{type:'api_key',key:pi.key}}};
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

function accountLabel(id) {
  return id === 'pi' ? 'Pi · OpenRouter API key' : AGENT_SIGNIN_PROVIDERS[id].label;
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

function openPeerAccountCopy(id) {
  if (!id || !accountCopyOwner()) {
    showControlToast('error', 'Use your local owner dashboard to copy accounts.');
    return;
  }
  routeTo('settings', 'accounts');
  renderAccountCopy();
  document.getElementById('account-copy')?.openForPeer?.(id);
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
  if (card.hidden) {
    card.clearTarget?.();
    return;
  }
  if (card.dataset.ready) {
    if (!card.active && agentAccountsVisible()) card.refreshTargets?.();
    return;
  }
  card.dataset.ready = '1';
  // Keep file handles only while reviewing. Never put credentials into the
  // DOM, storage, URL, application logs or a model-visible transcript.
  let choices = [];
  let version = 0;
  let busy = false;
  const select = document.getElementById('account-copy-target');
  const native = () => window.webkit?.messageHandlers?.accountPicker;
  const saved = document.getElementById('saved-account-picker');
  const savedList = document.getElementById('saved-account-list');
  const savedAll = document.getElementById('saved-accounts-all');
  const savedSend = document.getElementById('saved-account-send');
  const savedResult = document.getElementById('saved-account-result');
  const manual = document.getElementById('account-copy-manual');
  let pickerVersion = 0;
  const options = () => Array.from(savedList.querySelectorAll('input:enabled'));
  const selected = () => options().filter(o => o.checked).map(o => o.value);
  function refreshSelection() {
    const count = selected().length;
    savedAll.hidden = options().length < 2;
    savedAll.textContent = count === options().length ? 'Clear selection' : 'Select all';
    savedSend.disabled = busy || !count;
    savedSend.textContent = count
      ? 'Copy ' + count + (count === 1 ? ' account' : ' accounts') + ' to ' + selectedName()
      : 'Copy to ' + selectedName();
  }
  function clearPicker() {
    pickerVersion++;
    saved.hidden = manual.hidden = true;
    savedList.replaceChildren();
    savedResult.textContent = '';
    savedSend.disabled = true;
    savedAll.hidden = true;
  }
  async function savedAccounts() {
    clearPicker();
    const version = pickerVersion;
    if (!targets.has(select.value) && native()) {
      destination.textContent = targets.size ? '' : 'Pair a computer with Full control to manage its accounts here.';
      return;
    }
    if (!native()) {
      manual.hidden = false;
      document.getElementById('account-copy-manual-hint').textContent = targets.has(select.value)
        ? 'The installed Mac app can find your saved accounts. You can also import a login file here.'
        : 'Choose another computer to send it accounts, or sign in below to add one here.';
      return;
    }
    saved.hidden = false;
    savedResult.textContent = 'Checking accounts on this Mac…';
    let available;
    try { available = await native().postMessage({action:'available'}); } catch {}
    if (version !== pickerVersion || !card.active || !accountCopyOwner()) return;
    if (!Array.isArray(available)) {
      savedResult.textContent = 'Couldn’t check accounts. Reopen the Intendant app and try again.';
      return;
    }
    savedResult.textContent = '';
    const ids = ['codex','claude','kimi','pi','agy'].filter(id => available.includes(id));
    if (!ids.length) {saved.hidden = true; return;}
    for (const id of ids) {
      const row = document.createElement('label');
      row.className = 'saved-account-row';
      const control = document.createElement('input');
      control.type = 'checkbox';
      control.value = id;

      const name = document.createElement('span');
      name.append(control, id === 'pi' ? 'Pi' : accountLabel(id));
      const detail = document.createElement('small');
      detail.textContent = id === 'pi' ? 'OpenRouter key' : '';
      row.append(name, detail);
      savedList.appendChild(row);
    }
    refreshSelection();
  }
  savedAll.addEventListener('click', () => {
    const all = options();
    const check = selected().length !== all.length;
    for (const control of all) control.checked = check;
    refreshSelection();
  });
  savedList.addEventListener('change', refreshSelection);
  savedSend.addEventListener('click', async () => {
    const peer = targets.get(select.value);
    const accounts = selected();
    if (!peer || busy || !accounts.length || !card.active || !accountCopyOwner()) return;
    busy = true;
    const current = pickerVersion;
    const chosen = options();
    for (const c of chosen) c.disabled = true;
    document.getElementById('agent-account-list').inert = true;
    select.disabled = savedAll.disabled = savedSend.disabled = true;
    savedResult.textContent = 'Approve the copy on this Mac.';
    const messages = {
      saved:'Copied to ' + selectedName(), exists:'Already has a login. Skipped.',
      verified:'Copied and verified on ' + selectedName() + '.',
      not_portable:'The CLI couldn’t use this copy. Nothing was saved. Use Sign in above.',
      unavailable:'This login is no longer available.', unsupported:'Sign in on the destination.',
      refused:'Check the connection and Full control grant.', unconfirmed:'Couldn’t verify the copy.'
    };
    try {
      const receipt = await native().postMessage({action:'copy', destination:peer, accounts});
      if (current !== pickerVersion) return;
      if (receipt?.cancelled) { savedResult.textContent = 'Cancelled. No accounts were copied.'; return; }
      savedResult.textContent = accounts.map(id => {
        const status = receipt?.results?.[id];
        if (status === 'saved' || status === 'verified' || status === 'exists') chosen.find(c => c.value === id).checked = false;
        return accountLabel(id) + ' · ' + (messages[status] || messages.unconfirmed);
      }).join('\n');
    } catch {
      savedResult.textContent = 'Couldn’t complete the copy. Reconnect and try again.';
    } finally {
      busy = false;
      document.getElementById('agent-account-list').inert = false;
      select.disabled = savedAll.disabled = false;
      accountCenterRefresh();
      for (const c of chosen) c.disabled = false;
      refreshSelection();
    }
  });
  const targets = new Map();
  const install = document.getElementById('agent-batch-install');
  const progress = document.getElementById('agent-batch-status');
  let poll, installVersion = 0;
  function stopWatching() {
    installVersion++;
    clearTimeout(poll);
    install.disabled = true;
    progress.replaceChildren();
  }
  async function installers(start) {
    if (select.disabled || !card.active || !accountCopyOwner()) return;
    const peer = targets.get(select.value);
    if (select.value && !peer) return;
    const current = ++installVersion;
    const name = selectedName();
    clearTimeout(poll);
    install.disabled = true;
    if (start) progress.textContent = 'Requesting installation on ' + name + '…';
    const body = {backend:'all',status_only:!start};
    if (peer) body.destination = peer;
    const response = await daemonApi.request('api_external_agent_install',body).catch(()=>null);
    if (current !== installVersion || !card.active || !accountCopyOwner()) return;
    const rows = response?.body?.installs;
    if (!response?.ok || !Array.isArray(rows) || !rows.length) {
      progress.textContent = response?.body?.error || 'Couldn’t check installers on ' + name + '. Reconnect or update Intendant.';
      return;
    }
    const labels = {waiting_approval:'Waiting for approval',running:'Installing',succeeded:'Installed',failed:'Failed',refused:'Blocked',declined:'Declined'};
    progress.replaceChildren(...rows.filter(r=>r.state!=='idle').map(row => {
      const item = document.createElement('span');
      item.dataset.state = row.state;
      item.textContent = row.label + (labels[row.state] ? ' · ' + labels[row.state] : '');
      return item;
    }));
    const pending = rows.some(r=>r.state === 'waiting_approval' || r.state === 'running');
    if (pending) {
      progress.dataset.polling = "1";
      poll = setTimeout(()=>installers(false),2500);
    } else {
      install.disabled = false;
      if (start || progress.dataset.polling) {
        delete progress.dataset.polling;
        accountCenterRefresh();
      }
      if (!peer && rows.some(r=>r.state === 'succeeded')) refreshExternalAgentAvailability({refresh:true});
    }
  }
  install.addEventListener('click',()=>installers(true));
  let preferredId = '';
  let refresh = 0;
  const localName = () => selfHostLabel || location.host || 'This computer';
  function selectedName() {
    return targets.get(select.value)?.label || (select.value ? select.value : localName());
  }
  function describeTarget() {
    const target = targets.get(select.value);
    if (select.value && !target) { loadDestinations(select.value); return; }
    preferredId = select.value;
    const name = selectedName();
    destination.textContent = target ? 'Direct connection · ' + target.origin : '';
    destination.title = target ? 'Pinned certificate ' + target.pin : '';
    document.getElementById('agent-account-context').textContent = 'You’re managing accounts and installs on ' + name + '.';
    document.getElementById('agent-account-model-link').hidden = !!target;
    document.getElementById('agent-signin-section').hidden = true;
    accountCenterSelect(target || null, name);
    submit.textContent = target ? 'Copy to ' + selectedName() : 'Copy accounts';
    savedAccounts();
    stopWatching();
    installers(false);
  }
  async function loadDestinations(preferred) {
    card.active = true;
    accountCenterClear();
    const current = ++refresh;
    stopWatching();
    clearPicker();
    reset();
    targets.clear();
    select.replaceChildren(new Option('Checking computers…', ''));
    select.disabled = choose.disabled = files.disabled = true;
    destination.textContent = '';
    document.getElementById('agent-account-context').textContent = 'Checking computers…';
    const response = await daemonApi.request('api_peers').catch(() => null);
    if (current !== refresh || !card.active || !accountCopyOwner()) return;
    const entries = response?.ok ? response.body?.account_destinations : null;
    select.replaceChildren(new Option('This computer · ' + localName(), ''));
    for (const target of Array.isArray(entries) ? entries : []) {
      if (!target?.peer_id || !/^[a-f0-9]{64}$/.test(target.pin) || !target.origin) continue;
      targets.set(target.peer_id, target);
      const display = target.label || target.peer_id;
      const duplicate = entries.some(other=>other?.peer_id!==target.peer_id && other?.label===display);
      select.add(new Option(display + (duplicate ? ' · ' + target.origin : ''), target.peer_id));
    }
    if (preferred && !targets.has(preferred)) {
      // Never let a lost peer turn into a local import.
      select.add(new Option('Computer unavailable',preferred));
      select.value=preferred;
      select.disabled=false;
      destination.textContent = 'Check Full control and the connection, then refresh.';
      document.getElementById('agent-account-context').textContent = 'Selected computer unavailable.';
      document.getElementById('agent-account-model-link').hidden = true;
      return;
    }
    select.value = preferred || '';
    select.disabled = choose.disabled = files.disabled = false;
    describeTarget();
    if (preferred) {
      card.scrollIntoView({block:'center'});
      select.focus({preventScroll:true});
    }
  }
  card.openForPeer = id => {
    if (busy || accountCenterLocked()) {
      showControlToast('info','Finish or cancel the current account action before changing computers.');
      return;
    }
    preferredId = id;
    loadDestinations(id);
  };
  card.clearTarget = () => {
    if (!card.active) return;
    card.active=false; refresh++; reset(); stopWatching(); clearPicker(); accountCenterClear();
  };
  card.refreshTargets = () => {
    if (!busy && !accountCenterLocked()) loadDestinations(preferredId);
  };
  select.addEventListener('change', () => { reset(); describeTarget(); });
  document.getElementById('account-refresh').addEventListener('click',card.refreshTargets);
  if (agentAccountsVisible()) card.refreshTargets();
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
  clear.addEventListener('click', reset);
  choose.addEventListener('click', () => files.click());
  files.addEventListener('change', async () => {
    const selected = Array.from(files.files || []);
    files.value = '';
    if (!selected.length) return;
    const current = ++version;
    result.textContent = '';
    const additions = [];
    if (selected.length > 4) {
      result.textContent = 'Choose up to four login files, one per agent.';
      return;
    }
    for (const file of selected) {
      const item = await read(file);
      if (current !== version) return;
      if (!item || additions.some(c => c.provider === item.provider)) {
        result.textContent = 'Choose one supported login per agent. Your selection hasn’t changed.';
        return;
      }
      additions.push({ provider: item.provider, file });
    }
    // A file picker usually can't select items from several folders at once.
    choices = choices.filter(c => !additions.some(a => a.provider === c.provider)).concat(additions);
    review.replaceChildren();
    for (const choice of choices) {
      const row = document.createElement('div');
      row.textContent = accountLabel(choice.provider) + ' · ' + choice.file.name;
      review.appendChild(row);
    }
    submit.hidden = clear.hidden = !choices.length;
  });
  submit.addEventListener('click', async () => {
    if (busy || select.disabled || !choices.length || !accountCopyOwner()) return;
    const peer = targets.get(select.value);
    if (select.value && !peer) return;
    const name = selectedName();
    const batch = [...choices];
    const names = batch.map(c => accountLabel(c.provider)).join(', ');
    const current = version;
    const accepted = await showDashboardConfirm({
      title: 'Copy accounts to ' + name + '?',
      message: names + ' will be saved on ' + name + '. Existing logins will be skipped.' +
        (peer ? '\n' + peer.origin + ' · Certificate ' + peer.pin.slice(0, 12) + '…' : ''),
      warning: 'The destination keeps these credentials after you disconnect. Revoking computer access won’t revoke an API key or sign out an account.',
      confirmLabel: 'Copy accounts',
    });
    if (current !== version || !accepted || busy || !accountCopyOwner()) return;
    busy = true;
    reset();
    document.getElementById('agent-account-list').inert = true;
    select.disabled = choose.disabled = files.disabled = true;
    const report = [];
    try {
      for (const choice of batch) {
        const name = accountLabel(choice.provider);
        result.textContent = 'Copying ' + name + '…';
        const item = await read(choice.file);
        if (!accountCopyOwner() || item?.provider !== choice.provider) {
          report.push(name + ' · Selection or access changed. Select the file again.');
          continue;
        }
        try {
          const payload = peer ? {destination:peer, selection:item} : item;
          const response = await daemonApi.request('api_agent_account_import', payload);
          report.push(name + ' · ' + (response.ok && response.body?.saved ? 'Saved on ' + selectedName() + '. Start a new session to use it.'
            : response.body?.error || 'Couldn’t save the login. Check this computer’s account.'));
        } catch {
          report.push(name + ' · Couldn’t verify the result. Check sign-in before retrying.');
        }
      }
      result.textContent = report.join('\n');
      accountCenterRefresh();
      if (!peer) {
        refreshExternalAgentAvailability({ refresh: true });

      }
    } finally {
      busy = false;
      document.getElementById('agent-account-list').inert = false;
      select.disabled = choose.disabled = files.disabled = false;
    }
  });
}
