// A saved route, an address from another computer and an accepted
// invitation have different authority. Only the destination can grant access.
// Applies only to new personal pairings. Never use this as an inbound
// request fallback, a remembered grant, or an agent enrollment default.
const PERSONAL_PEER_PROFILE = 'peer-root';

function openComputerPairing(mode, helper = '') {
  routeTo('access', 'peers');
  setDaemonPairingMode(mode);
  refreshComputerHelpers(helper);
  if (helper && !pendingPairing && !pairingInFlight) {
    document.getElementById('peer-change-address')?.click();
    findComputerAddresses();
  }
  document.querySelector('[data-daemon-pairing-mode].active')?.focus();
}

function renderOwnComputerAddress(card) {
  const select = document.getElementById('peer-my-route');
  if (!select) return;
  const pins = card.auth?.transport?.server_cert_fingerprints;
  const fingerprint = Array.isArray(pins) && pins.length === 1 ? pins[0] : '';
  const routes = new Map();
  for (const spec of Array.isArray(card.transports) ? card.transports : []) {
    if (spec?.type !== 'intendant-ws' || spec.relay) continue;
    try {
      const url = new URL(spec.url);
      if (url.protocol !== 'wss:' || url.search || url.hash || url.username || url.password ||
          !['/ws', '/'].includes(url.pathname) ||
          /^(?:127\.|localhost\.?$|0\.0\.0\.0$|\[::1?\]$)/i.test(url.hostname)) continue;
      url.protocol = 'https:';
      const encoded = 'intendant-address-v1:' + fingerprint + '@' + url.origin;
      routes.set(url.origin, parseComputerAddress(encoded) ? encoded : url.origin);
    } catch { /* Ignore malformed advertisements. */ }
  }
  const previous = select.value;
  select.replaceChildren(...Array.from(routes, ([origin, value]) => new Option(origin, value, false, previous === value)));
  document.getElementById('peer-my-address').hidden = !routes.size;
  document.getElementById('peer-address-unavailable').hidden = !!routes.size;
}

function refreshComputerHelpers(preferred = '') {
  const select = document.getElementById('peer-helper-select');
  if (!select) return;
  const previous = preferred || select.value;
  const options = daemons.filter(peer => peer.connected && peer.host_id &&
    peer.grant?.operations?.includes('peer.inspect'));
  select.replaceChildren(...options.map(peer => new Option(peer.label || peer.host_id, peer.host_id)));
  if (options.some(peer => peer.host_id === previous)) select.value = previous;
  document.getElementById('peer-helper').hidden = !options.length || !document.getElementById('peer-address-selection').hidden;
  if (previous !== select.value) resetComputerResults();
}

let computerSearch = 0;
function resetComputerResults() {
  computerSearch++;
  document.getElementById('peer-helper-results')?.replaceChildren();
  document.getElementById('peer-helper-status').textContent = '';
}

// Only display a canonical destination. The actual pin is enforced by the
// requester, even if the user pastes an address from a different computer.
function parseComputerAddress(value) {
  const parts = /^intendant-address-v1:([0-9a-f]{64})@(https:\/\/[^\s/?#@]{1,312})$/.exec(value);
  if (!parts) return null;
  try {
    const url = new URL(parts[2]);
    if (url.origin !== parts[2]) return null;
    return { origin: url.origin, pin: parts[1] };
  } catch { return null; }
}

function publicComputerAddresses(data) {
  const entries = [];
  if (!Array.isArray(data?.introductions) || !Array.isArray(data?.peers)) return entries;
  const snapshots = new Map(data.peers.map(p => [p.id, p]));
  for (const item of data.introductions) {
    const peer = snapshots.get(item?.peer_id);
    const destination = parseComputerAddress(item?.address);
    if (!destination || peer?.connection_state?.state !== 'connected') continue;
    entries.push({ ...destination, address: item.address, id: peer.id, label: peer.label || peer.id });
  }
  return entries;
}

function renderComputerAddress() {
  const value = document.getElementById('daemon-request-target-url').value.trim();
  const target = parseComputerAddress(value);
  const preview = document.getElementById('peer-request-preview');
  const selection = document.getElementById('peer-address-selection');
  document.getElementById('peer-address-entry').hidden = !!target;
  selection.hidden = !target;
  document.getElementById('peer-selected-name').textContent = target?.origin || '';
  preview.textContent = target?.pin || '';
  if (target) document.getElementById('peer-helper').hidden = true;
  const profile = document.getElementById('daemon-request-profile');
  document.getElementById('peer-profile-hint').textContent = peerProfileMeta(profile.value).summary;
}

async function findComputerAddresses() {
  const helper = document.getElementById('peer-helper-select');
  const via = helper.value;
  resetComputerResults();
  if (!via) return;
  const current = computerSearch;
  const status = document.getElementById('peer-helper-status');
  const list = document.getElementById('peer-helper-results');
  status.textContent = 'Checking connected computers…';
  try {
    // Explicit peer target. Never retry against this dashboard on failure.
    const response = await daemonApi.request('api_peers', {}, { target: via });
    if (current !== computerSearch || via !== helper.value) return;
    if (!response.ok) throw new Error();
    const choices = publicComputerAddresses(response.body).filter(entry =>
      entry.id !== selfPeerId && !daemons.some(p => p.host_id === entry.id));
    status.textContent = choices.length
      ? 'Select an address, then ask that computer for access.'
      : 'No new direct connections found. You can also paste a shared address below.';
    for (const item of choices) {
      const pick = document.createElement('button');
      pick.className = 'acc-btn';
      pick.type = 'button';
      pick.textContent = item.label + ' · ' + item.origin;
      pick.addEventListener('click', () => {
        const input = document.getElementById('daemon-request-target-url');
        if (input.disabled) return;
        input.value = item.address;
        renderComputerAddress();
        document.getElementById('daemon-request-profile').focus();
      });
      list.appendChild(pick);
    }
  } catch {
    if (current === computerSearch) status.textContent =
      'Couldn’t list these connections. Use Copy address on the other computer and paste it below.';
  }
}

// Refresh on click. Never use a remembered URL, a card-supplied hint or
// an intermediary's bearer token for an owner sign-in.
async function computerAddressAction(id, accounts) {
  try {
    const response = await daemonApi.request('api_peers');
    const entry = response.ok && publicComputerAddresses(response.body).find(p => p.id === id);
    if (!entry) {
      showControlToast('error', 'A direct connection with a pinned certificate is needed. Open the computer’s trusted dashboard.');
      return;
    }
    if (accounts) {
      const ok = await showDashboardConfirm({
        title: 'Open agent accounts on ' + entry.label + '?',
        message: entry.origin + '\nCertificate SHA-256\n' + entry.pin,
        warning: 'Verify the address and certificate before signing in. You need your own access to this computer.',
        confirmLabel: 'Open dashboard', danger: false,
      });
      if (ok) openExternalUrlOrExplain(entry.origin + '/app#settings/accounts');
    } else {
      await navigator.clipboard.writeText(entry.address);
      showControlToast('success', 'Address copied. Paste it into Get access on the other computer. Approval is still required.');
    }
  } catch {
    showControlToast('error', accounts ? 'Couldn’t open this computer’s dashboard.' : 'Couldn’t copy the address. Check the connection and clipboard permission.');
  }
}

let pendingPairing = null;
let pairingInFlight = false;
function setPairingBusy(busy) {
  pairingInFlight = busy;
  for (const id of ['peer-change-address', 'daemon-request-target-url', 'daemon-request-profile', 'daemon-request-label',
    'daemon-request-id', 'daemon-request-btn', 'daemon-request-complete-btn']) {
    document.getElementById(id).disabled = busy || Boolean(pendingPairing);
  }
  const stop = document.getElementById('peer-request-stop');
  stop.hidden = !pendingPairing;
  stop.disabled = busy;
}

function finishPairingCheck(message, kind) {
  clearTimeout(pendingPairing?.timer);
  pendingPairing = null;
  setPairingBusy(false);
  document.getElementById('daemon-request-code').textContent = '';
  setDaemonPairingStatus('daemon-request-status', message, kind);
}

function schedulePairingCheck() {
  const current = pendingPairing;
  if (!current) return;
  if (Date.now() >= current.until) {
    finishPairingCheck('Checking ended. Use Request details to check again.', 'warn');
    return;
  }
  current.timer = window.setTimeout(() => {
    if (pendingPairing !== current) return;
    if (document.hidden) schedulePairingCheck();
    else completeDaemonAccessRequest();
  }, 3500);
}

async function requestDaemonAccess() {
  if (pairingInFlight || pendingPairing) return;
  const target = document.getElementById('daemon-request-target-url').value.trim();
  const profile = document.getElementById('daemon-request-profile').value;
  const label = document.getElementById('daemon-request-label').value.trim();
  const destination = parseComputerAddress(target);
  if (!destination && !/^https?:\/\//.test(target)) {
    finishPairingCheck('Paste a shared computer address or an HTTPS URL.', 'error');
    return;
  }
  const body = { target_url: target, profile };
  if (label) body.label = label;
  setPairingBusy(true);
  setDaemonPairingStatus('daemon-request-status', 'Sending request…');
  try {
    const response = await daemonApi.request('api_peer_pairing_request_access', body);
    const result = response.body || {};
    if (!response.ok || !result.request_id || !result.code) throw new Error(result.error || 'Request failed');
    document.getElementById('daemon-request-id').value = result.request_id;
    const prompt = document.getElementById('daemon-request-code');
    prompt.textContent = 'Match this code on the other computer';
    const digits = document.createElement('strong');
    digits.textContent = result.code;
    prompt.appendChild(digits);
    prompt.scrollIntoView({ block: 'nearest' });
    pendingPairing = {
      id: result.request_id,
      until: Date.now() + 10 * 60 * 1000,
    };
    setDaemonPairingStatus('daemon-request-status', 'Waiting for approval. Checking automatically…', 'ok');
    schedulePairingCheck();
  } catch (error) {
    finishPairingCheck('Couldn’t request access. ' + error.message, 'error');
  } finally {
    setPairingBusy(false);
  }
}

async function completeDaemonAccessRequest() {
  if (pairingInFlight) return;
  const requestId = pendingPairing?.id || document.getElementById('daemon-request-id').value.trim();
  if (!requestId) return finishPairingCheck('Enter a request ID to check approval.', 'error');
  setPairingBusy(true);
  try {
    // Polling may install the identity. No retry on an ambiguous outcome.
    const resp = await daemonApi.request('api_peer_pairing_request_access_poll', { request_id: requestId });
    const result = resp.body || {};
    if (!resp.ok) throw new Error(result.error || 'Check the connection.');
    if (result.status === 'approved' && result.card_url) {
      finishPairingCheck('Access granted. The connection is saved on this computer.', 'ok');
      document.getElementById('daemon-request-id').value = '';
      await refreshPeersFromApi();
      window.setTimeout(refreshPeersFromApi, 1200);
    } else if (result.status === 'pending') {
      setDaemonPairingStatus('daemon-request-status', 'Waiting for the other computer to approve.', 'ok');
      schedulePairingCheck();
    } else {
      finishPairingCheck(result.status === 'denied' ? 'The other computer declined the request.' :
        result.status === 'expired' ? 'The request expired. Send a new one.' : 'Couldn’t confirm approval.', 'error');
    }
  } catch (error) {
    finishPairingCheck('Checking stopped. ' + error.message + ' Check again in Request details.', 'error');
  } finally {
    setPairingBusy(false);
  }
}

// Only the target owner supplies folders, never the incoming request.
// Keep the selected folder visible, editable and absent on profile changes.
function peerGrantFolderPicker(select) {
  const row = document.createElement('label');
  row.className = 'peer-grant-folder';
  const caption = document.createElement('span');
  const field = document.createElement('input');
  field.type = 'text';
  field.autocomplete = 'off';
  field.placeholder = 'Absolute path · leave blank for no files';
  row.append(caption, field);
  select.closest('.daemon-pairing-row').after(row);
  const refresh = () => {
    const access = peerProfileMeta(select.value).files;
    row.hidden = !access;
    field.disabled = !access;
    caption.textContent = access === 'read' ? 'Folder to share for viewing' : 'Folder to share for reading and writing';
  };
  select.addEventListener('change', refresh);
  refresh();
  // A private, rooted project can be offered on the issuer's screen.
  // Never change the selection after the owner begins interacting.
  const initial = select.value;
  let untouched = true;
  const touched = () => { untouched = false; };
  field.addEventListener('input', touched);
  field.addEventListener('focus', touched);
  select.addEventListener('change', touched);
  if (initial === PERSONAL_PEER_PROFILE) {
    daemonApi.request('api_project_root').then(response => {
      const path = response.body?.project_root;
      if (untouched && row.isConnected && response.ok && typeof path === 'string' && path) field.value = path;
    }).catch(() => {});
  }
  return row;
}

function peerGrantFolders(select) {
  const input = select?.closest('.peer-extra, .daemon-access-request-card')?.querySelector('.peer-grant-folder input');
  return input && !input.disabled && input.value.trim() ? [input.value.trim()] : [];
}

function bindComputerPairing() {
  for (const id of ['daemon-request-profile', 'daemon-invite-profile']) {
    const select = document.getElementById(id);
    select.innerHTML = renderPeerProfileOptions(PERSONAL_PEER_PROFILE, 'peer');
    const personal = select.querySelector('option[value="' + PERSONAL_PEER_PROFILE + '"]');
    personal.textContent = 'Full control · my own computer';
    select.prepend(personal);
    select.value = PERSONAL_PEER_PROFILE;
  }
  const invite = document.getElementById('daemon-invite-profile');
  const folder = peerGrantFolderPicker(invite);
  const showInviteAccess = () => {
    document.getElementById('peer-invite-hint').textContent = peerProfileMeta(invite.value).summary;
    // A displayed invite has already minted a grant. Do not let it
    // appear to adopt the new selection after the fact.
    const output = document.getElementById('daemon-invite-output');
    if (output.value) {
      output.value = '';
      document.getElementById('daemon-invite-copy-btn').disabled = true;
      setDaemonPairingStatus('daemon-invite-status', 'The earlier invitation is still valid. Revoke it below to remove access.', 'warn');
    }
  };
  invite.addEventListener('change', showInviteAccess);
  folder.addEventListener('input', showInviteAccess);
  showInviteAccess();
  const on = (id, event, fn) => document.getElementById(id)?.addEventListener(event, fn);
  on('peer-copy-route', 'click', async () => {
    const route = document.getElementById('peer-my-route');
    if (!route.value) return;
    try {
      await navigator.clipboard.writeText(route.value);
      showControlToast('success', 'Address copied. Paste it into Get access on the other computer.');
    } catch {
      showControlToast('error', 'Allow clipboard access or enter the displayed address manually.');
    }
  });
  on('peer-helper-select', 'change', resetComputerResults);
  on('peer-helper-find', 'click', findComputerAddresses);
  on('peer-request-stop', 'click', () => finishPairingCheck('Checking stopped. The request remains open until the other computer decides or it expires.', 'warn'));
  on('peer-change-address', 'click', () => {
    const input = document.getElementById('daemon-request-target-url');
    input.value = '';
    document.querySelector('#peer-address-selection details').open = false;
    renderComputerAddress();
    refreshComputerHelpers();
    input.focus();
  });
  on('daemon-request-target-url', 'input', () => {
    renderComputerAddress();
    if (document.getElementById('peer-address-entry').hidden) document.getElementById('daemon-request-profile').focus();
  });
  on('daemon-request-profile', 'change', renderComputerAddress);
  renderComputerAddress();
  refreshComputerHelpers();
}
