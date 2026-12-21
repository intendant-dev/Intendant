// A pairing belongs to this dashboard and never follows a selected peer.
// The grant takes effect only after the phone confirms secure storage.
(() => {
  const el = key => document.getElementById('phone-pair-' + key);
  const dialog = el('dialog');
  let invite = null;
  let timer = 0;
  let generation = 0;
  let confirming = false;

  async function request(payload) {
    const response = await fetch('/api/access/phone', {
      method: 'POST', cache: 'no-store',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(payload),
    });
    const data = await response.json().catch(() => null);
    if (!response.ok || !data) throw new Error(data?.error || 'Check the connection to this computer.');
    return data;
  }
  function reset() {
    ++generation;
    clearInterval(timer);
    if (invite) request({action:'cancel', id:invite.id}).catch(() => {});
    invite = null;
    el('assist').open = false;
    el('assist').hidden = true;
    el('offer-status').textContent = '';
    el('helper').replaceChildren();
    el('qr').width = 0;
    el('network').hidden = true;
    el('away').hidden = true;
    el('relay').checked = false;
    el('qr').hidden = true;
    el('code').value = '';
    el('confirm').disabled = true;
  }
  function fail(message) {
    reset();
    el('status').textContent = message;
    el('retry').hidden = false;
    el('confirm').hidden = true;
  }
  async function start(ip, allow_relay = true) {
    reset();
    const serial = generation;
    el('retry').hidden = true;
    el('confirm').hidden = false;
    el('status').textContent = 'Preparing a private connection…';
    el('ip').disabled = true;
    try {
      // The first click can arrive while the host is still registering.
      // Give Connect a chance before offering a local-only QR.
      if (allow_relay && accessConnectStatus?.phone_service && accessConnectStatus.configured) {
        for (let i = 0; i < 12 && !accessConnectStatus.registered && !accessConnectStatus.last_error; i++) {
          el('status').textContent = 'Connecting…';
          await new Promise(resolve => setTimeout(resolve, 500));
          if (serial !== generation) return;
        }
      }
      const data = await request({action:'start', ip, allow_relay});
      if (serial !== generation) {
        request({action:'cancel', id:data.id}).catch(() => {});
        return;
      }
      invite = data;
      listHelpers(serial);
      el('away').hidden = data.relay_available !== true;
      el('relay').checked = data.using_relay === true;
      el('help').textContent = data.using_relay
        ? 'Scan with Intendant on your phone. Mobile data or Wi-Fi works.'
        : 'Local pairing. Scan with Intendant while your phone can reach this computer directly.';
      el('ip').replaceChildren(...data.addresses.map(a => new Option(a, a, false, a === data.ip)));
      el('network').hidden = data.using_relay || data.addresses.length < 2;
      const canvas = el('qr');
      const scale = 6;
      canvas.width = canvas.height = (data.rows.length + 8) * scale;
      const ctx = canvas.getContext('2d');
      ctx.fillStyle = '#fff';
      ctx.fillRect(0,0,canvas.width,canvas.height);
      ctx.fillStyle = '#000';
      data.rows.forEach((row,y) => [...row].forEach((dot,x) => {
        if (dot === '1') ctx.fillRect((x+4)*scale,(y+4)*scale,scale,scale);
      }));
      canvas.hidden = false;
      const end = Date.now() + data.seconds*1000;
      function tick() {
        const left = Math.ceil((end - Date.now()) / 1000);
        if (left <= 0) return fail('This code expired. Generate a new one to pair.');
        el('status').textContent = 'Expires in ' + Math.floor(left/60) + ':' + String(left%60).padStart(2,'0');
      }
      tick();
      timer = setInterval(tick, 1000);
      el('code').focus({preventScroll:true});
    } catch (error) {
      if (serial === generation) fail(error.message);
    } finally {
      if (serial === generation || !invite) el('ip').disabled = false;
    }
  }
  async function listHelpers(serial) {
    try {
      const result = await daemonApi.request('api_peer_pairing_identities');
      if (!result.ok || generation !== serial || !invite || confirming) return;
      const peers = (result.body?.identities || []).filter(p => p.active && p.class === 'peer');
      if (!peers.length) return;
      el('helper').replaceChildren(...peers.map(p => new Option(
        (p.label || 'Computer') + ' · ' + p.fingerprint.slice(0, 12), p.fingerprint)));
      el('assist').hidden = false;
      el('helper').disabled = false;
      el('offer').disabled = false;
    } catch { /* QR pairing is independent of helper availability. */ }
  }
  el('offer').onclick = async () => {
    if (!invite || confirming || el('offer').disabled || !el('helper').value) return;
    const serial = generation;
    el('helper').disabled = true;
    el('offer').disabled = true;
    const fingerprint = el('helper').value;
    try {
      await request({ action:'share', id:invite.id, fingerprint });
      if (generation === serial && invite) el('offer-status').textContent =
        'On your phone, open Computers → Find through a computer. Confirm the digits here before the invitation expires.';
    } catch {
      if (generation === serial && invite) fail('Couldn’t verify sharing. Generate a new code.');
    }
  };
  el('open').onclick = () => {
    el('name').value = 'My phone';
    el('network').hidden = true;
    dialog.showModal();
    start();
  };
  el('ip').onchange = event => start(event.target.value, false);
  el('relay').onchange = event => start(undefined, event.target.checked);
  el('retry').onclick = () => start(el('ip').value || undefined);
  el('cancel').onclick = () => dialog.close();
  dialog.addEventListener('cancel', event => { if (confirming) event.preventDefault(); });
  dialog.onclose = reset;
  el('form').oninput = () => {
    el('confirm').disabled = confirming || !invite || !el('form').checkValidity() || !el('name').value.trim();
  };
  el('form').onsubmit = async event => {
    event.preventDefault();
    if (confirming || !invite || el('confirm').disabled) return;
    confirming = true;
    clearInterval(timer);
    const id = invite.id;
    invite = null;
    const name = el('name').value.trim();
    const code = el('code').value;
    for (const field of el('form').elements) field.disabled = true;
    el('status').textContent = 'Connecting your phone…';
    try {
      await request({action:'confirm', id, name, code, allow_relay:el('relay').checked});
      dialog.close();
      showControlToast('success', 'Phone paired. Manage access in People & Devices.');
      refreshAccessOverviewFromApi({silent:true}).catch(() => {});
    } catch (error) {
      fail(error.message);
    } finally {
      confirming = false;
      for (const field of el('form').elements) field.disabled = false;
      el('confirm').disabled = true;
    }
  };
})();
