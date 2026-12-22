// One owner dashboard, one selected computer. Every async result belongs
// to its original view. Losing a route never changes the target to local.
let accountCenter = null;

function accountCenterLocked() {
  return !!(accountCenter?.flow || accountCenter?.busy);
}

function accountCenterClear() {
  clearTimeout(accountCenter?.timer);
  accountCenter = null;
  document.getElementById('agent-account-list')?.replaceChildren();
}

function accountCenterSelect(peer, name) {
  accountCenterClear();
  const view = {peer, name, rows:[], generation:0, flow:null, timer:null, busy:false, error:'', message:''};
  accountCenter = view;
  accountCenterRender(view);
  accountCenterRefresh();
}

async function accountCenterRequest(view, action, fields = {}) {
  if (view !== accountCenter || !accountCopyOwner()) throw new Error('Choose the computer again.');
  const payload = {action,...fields};
  if (view.peer) payload.destination = view.peer;
  // Choose the current transport once. A timed-out sign-out or code
  // submission must not replay through HTTP after a tunnel failure.
  const fallback = dashboardControlTransport?.canUseRpc() ? 'never' : 'auto';
  const response = await daemonApi.request('api_agent_account_action',payload,{timeoutMs:24000,retries:0,fallback});
  if (!response.ok) throw new Error(response.body?.error || 'Check the connection to ' + view.name + '.');
  return response.body;
}

async function accountCenterRefresh() {
  const view = accountCenter;
  if (!view || accountCenterLocked() || view.loading || view.keyForm) return;
  const generation = ++view.generation;
  view.loading = true;
  try {
    const data = await accountCenterRequest(view,'list');
    if (!Array.isArray(data?.accounts) || !data.accounts.length) throw new Error('Update Intendant on ' + view.name + ' to manage accounts.');
    if (view.generation !== generation) return;
    view.rows = data.accounts;
    view.error = '';
    if (!view.peer && view === accountCenter) {
      for (const entry of view.rows) {
        const id = entry.provider === 'claude-code' ? 'claude' : entry.provider;
        if (!entry.managed && entry.signed_in && AGENT_SIGNIN_PROVIDERS[id]) {
          agentSigninRefresh(id,{force:true}).catch(()=>{});
        }
      }
    }
  } catch (e) {
    if (view.generation !== generation) return;
    view.error = e.message || 'Unable to check accounts.';
    view.rows = [];
  } finally {
    view.loading = false;
    if (view === accountCenter && generation === view.generation) accountCenterRender(view);
  }
}

function accountElement(tag, cls, text) {
  const el = document.createElement(tag);
  el.className = cls;
  if (text) el.textContent = text;
  return el;
}

function accountAgentLabel(id) {
  return id === 'pi' ? 'Pi' : id === 'claude-code' ? 'Claude Code' : id === 'kimi' ? 'Kimi Code' : accountLabel(id);
}

function accountCenterRender(view) {
  if (!view || view !== accountCenter) return;
  const mount = document.getElementById('agent-account-list');
  const lock = accountCenterLocked();
  document.getElementById('account-copy-target').disabled = lock;
  document.getElementById('account-refresh').disabled = lock;
  for (const id of ['saved-account-picker','account-copy-manual']) document.getElementById(id).inert = lock;
  const items = [];
  if (view.error) items.push(accountElement('div','vault-error', view.error));
  if (view.message) items.push(accountElement('div','account-success', view.message));
  if (!view.rows.length && !view.error) items.push(accountElement('div','account-checking','Checking accounts on ' + view.name + '…'));
  for (const entry of view.rows) {
    const id = entry.provider;
    const label = accountAgentLabel(id);
    const row = accountElement('div','account-agent');
    row.id = 'agent-signin-card-' + (id === 'claude-code' ? 'claude' : id);
    row.dataset.agent = id;
    const header = accountElement('div','account-agent-line');
    const info = accountElement('div','account-agent-info');
    const signed = entry.signed_in === true;
    const active = view.flow?.provider === id;
    const status = !entry.installed ? 'Not installed' : entry.managed ? 'Managed access'
      : active ? 'Signing in on ' + view.name : entry.incomplete ? 'Finish setup'
      : signed ? 'Signed in' : entry.signed_in === false ? 'Signed out' : 'Sign-in status unknown';
    info.append(accountElement('strong','',label),accountElement('span',signed && !active ? 'account-ok' : '',status));
    if (id === 'pi') info.appendChild(accountElement('small','','· OpenRouter'));
    const actions = accountElement('div','account-agent-actions');
    const button = (text, fn, primary=false) => {
      const b = vaultButton(text,fn,{primary});
      b.disabled = lock && !active;
      actions.appendChild(b);
    };
    if (!entry.installed) {
      if (!view.peer && entry.provider) {
        button('Install',async()=>{
          if (view !== accountCenter || accountCenterLocked()) return;
          await agentInstallPropose(entry.provider);
          document.getElementById('account-copy').refreshTargets?.();
        });
      }
    } else if (!entry.managed && !active) {
      if (id !== 'pi') {
        button(entry.incomplete ? 'Finish setup' : signed ? 'Switch account' : 'Sign in',
          ()=>accountCenterStart(view,id), !signed);
      } else if (!signed) {
        button('Add key',()=>accountKeyForm(view),true);
      }
      if (signed) button('Sign out',()=>accountCenterSignOut(view,id));
    }
    header.append(info,actions); row.appendChild(header);
    if (active) row.appendChild(accountCenterSteps(view));
    if (id === 'pi' && view.keyForm) row.appendChild(view.keyForm);
    items.push(row);
  }
  mount.replaceChildren(...items);
  if (!view.peer && !lock) accountCenterUpdateReloads(view);
}

function accountCenterUpdateReloads(view) {
  if (!view || view !== accountCenter || view.peer) return;
  for (const entry of view.rows) {
    const id = entry.provider === 'claude-code' ? 'claude' : entry.provider;
    if (!entry.signed_in || !AGENT_SIGNIN_PROVIDERS[id]) continue;
    const row = document.getElementById('agent-signin-card-' + id);
    if (!row) continue;
    const previous = row.querySelector('.account-running');
    const count = agentSigninReloadCandidates(id).length;
    if (!count) { previous?.remove(); continue; }
    const panel = accountElement('details','account-running');
    panel.open = previous?.open || false;
    panel.append(accountElement('summary','',count + (count === 1 ? ' running session' : ' running sessions')),
      agentSigninReloadPanel(id,AGENT_SIGNIN_PROVIDERS[id]));
    if (previous) previous.replaceWith(panel);
    else row.appendChild(panel);
  }
}

function accountKeyForm(view) {
  if (view !== accountCenter || accountCenterLocked()) return;
  const form = accountElement('form','account-agent-actions account-key-entry');
  const key = accountElement('input','');
  key.type = 'password';
  key.autocomplete = 'off';
  key.required = true;
  key.placeholder = 'OpenRouter API key';
  key.setAttribute('aria-label',key.placeholder);
  const save = vaultButton('Save on ' + view.name,()=>form.requestSubmit(),{primary:true});
  const close = () => {
    key.value = '';
    view.keyForm = null;
    accountCenterRender(view);
  };
  form.append(key,save,vaultButton('Cancel',close));
  form.addEventListener('submit',async event=>{
    event.preventDefault();
    if (view !== accountCenter || accountCenterLocked() || !accountCopyOwner()) return;
    const item = selectedAgentLogin({openrouter:{type:'api_key',key:key.value.trim()}});
    if (!item) { key.setCustomValidity('Enter a valid OpenRouter API key.'); key.reportValidity(); return; }
    view.busy=true;
    close();
    try {
      const payload = view.peer ? {destination:view.peer,selection:item} : item;
      const reply = await daemonApi.request('api_agent_account_import',payload);
      if (!reply.ok || !reply.body?.saved) throw new Error(reply.body?.error || 'The key could not be saved.');
      accountCenterFinish(view,'OpenRouter key saved on ' + view.name + '.');
    } catch(e) { accountCenterFinish(view,'',e.message); }
  });
  key.addEventListener('input',()=>key.setCustomValidity(''));
  view.keyForm = form;
  accountCenterRender(view);
  key.focus();
}

function accountCenterFinish(view,message,error='') {
  if (view !== accountCenter) return;
  clearTimeout(view.timer);
  view.flow=null;
  view.busy=false;
  view.message=message;
  view.error=error;
  accountCenterRender(view);
  if (!error) {
    if (!view.peer) refreshExternalAgentAvailability({refresh:true});
    accountCenterRefresh();
  }
}

async function accountCenterSignOut(view,provider) {
  if (view !== accountCenter || accountCenterLocked()) return;
  const title = accountAgentLabel(provider) + (provider==='pi' ? ' · OpenRouter' : '');
  const ok = await showDashboardConfirm({
    title:'Sign out of ' + title + ' on ' + view.name + '?',
    message:'New sessions on ' + view.name + ' will need you to sign in again.',
    warning:provider==='claude-code' ? 'Claude may also remove its saved MCP and plugin logins on this computer.'
      : provider==='kimi' ? 'This removes the saved Kimi login on ' + view.name + '. Provider settings and sessions stay in place.'
      : 'This does not revoke copies on other computers.',
    confirmLabel:'Sign out',danger:true
  });
  if (!ok || view!==accountCenter || accountCenterLocked()) return;
  view.busy=true;
  view.message=view.error='';
  accountCenterRender(view);
  try {
    await accountCenterRequest(view,'sign_out',{provider});
    accountCenterFinish(view,'Signed out of ' + title + ' on ' + view.name + '.');
  } catch(e) { accountCenterFinish(view,'',e.message); }
}

function accountCenterStart(view,provider) {
  if (view!==accountCenter || accountCenterLocked()) return;
  view.message=view.error='';
  view.keyForm=null;
  const bytes=crypto.getRandomValues(new Uint8Array(16));
  view.flow={provider, id:Array.from(bytes,n=>n.toString(16).padStart(2,'0')).join(''),phase:'starting'};
  accountCenterRender(view);
  accountCenterStep(view,view.flow,'start');
}

async function accountCenterStep(view,flow,action,code) {
  if (view!==accountCenter || flow!==view.flow) return;
  clearTimeout(view.timer);
  const turn = ++view.generation;
  const fields = {provider:flow.provider,flow:flow.id};
  if (code) fields.code=code;
  if (action==='code') {
    flow.phase='verifying';
    view.error='';
    accountCenterRender(view);
  }
  try {
    const state=await accountCenterRequest(view,action,fields);
    if (view!==accountCenter || flow!==view.flow || turn!==view.generation) return;
    const name=accountAgentLabel(flow.provider);
    if (state.phase==='success') return accountCenterFinish(view,name + ' signed in on ' + view.name + '.');
    if (state.phase==='cancelled') return accountCenterFinish(view,'Sign-in cancelled.');
    if (['failed','timed_out'].includes(state.phase)) {
      return accountCenterFinish(view,'',name + ' sign-in ' + (state.phase==='timed_out'?'expired':'failed') + ' on ' + view.name + '. Try again.');
    }
    const changed = flow.phase!==state.phase || flow.url!==state.url || flow.user_code!==state.user_code;
    if (!['starting','awaiting_browser','awaiting_code','awaiting_user','verifying'].includes(state.phase)) {
      return accountCenterFinish(view,'','This sign-in is no longer active.');
    }
    Object.assign(flow,{phase:state.phase,url:state.url,user_code:state.user_code});
    if (changed || action!=='poll') accountCenterRender(view);
    view.timer=setTimeout(()=>accountCenterStep(view,flow,'poll'),1600);
  } catch(e) {
    if (view!==accountCenter || flow!==view.flow || turn!==view.generation) return;
    if (action==='code') {
      flow.phase='awaiting_code';
      view.error=e.message;
      accountCenterRender(view);
      view.timer=setTimeout(()=>accountCenterStep(view,flow,'poll'),1800);
    } else accountCenterFinish(view,'',e.message || 'Couldn’t reach ' + view.name + '.');
  }
}

function accountCenterSteps(view) {
  const flow = view.flow;
  const spec = AGENT_SIGNIN_PROVIDERS[flow.provider==='claude-code' ? 'claude' : flow.provider];
  const panel=accountElement('div','account-steps');
  const bar=accountElement('div','account-agent-actions');
  if (flow.url && flow.phase!=='verifying') {
    bar.appendChild(vaultButton(spec.openLabel,()=>{
      if (view!==accountCenter || flow!==view.flow) return;
      if (!openExternalUrl(flow.url)) {
        const anchor = accountElement('a','',spec.openLabel);
        anchor.href=flow.url; anchor.target='_blank'; anchor.rel='noopener noreferrer';
        bar.prepend(anchor);
      }
    },{primary:true}));
  } else bar.appendChild(accountElement('span','',flow.phase==='verifying'?'Verifying…':'Starting sign-in…'));
  bar.appendChild(vaultButton('Cancel',()=>accountCenterStep(view,flow,'cancel')));
  panel.appendChild(bar);
  if (flow.url && flow.phase!=='verifying') {
    if (flow.user_code) {
      const step=accountElement('div','account-agent-actions');
      step.append(accountElement('span','','Enter this code on the provider’s page'),accountElement('code','',flow.user_code),
        vaultButton('Copy code',()=>navigator.clipboard.writeText(flow.user_code).catch(()=>{})));
      panel.appendChild(step);
      if (spec.deviceWarning) panel.appendChild(accountElement('small','',spec.deviceWarning));
    } else if (spec.codeMethod) {
      const input = accountElement('input','');
      input.type='password'; input.autocomplete='off'; input.placeholder='Paste the authorization code';
      input.setAttribute('aria-label',input.placeholder);
      const submit=()=>{
        const code=input.value.trim();
        if (!code) {input.focus();return;}
        input.value='';
        accountCenterStep(view,flow,'code',code);
      };
      input.addEventListener('keydown',e=>{if (e.key==='Enter') {e.preventDefault();submit();}});
      const line=accountElement('div','account-agent-actions');
      line.append(input,vaultButton('Submit code',submit,{primary:true}));
      panel.appendChild(line);
    }
    panel.appendChild(accountElement('small','',spec.checkNote));
  }
  return panel;
}
