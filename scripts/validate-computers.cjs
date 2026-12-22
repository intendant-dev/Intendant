// Exercise the shipped dashboard and its normal HTTP adapter with an
// ephemeral browser and synthetic accounts. No daemon, credentials or WAN.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const root = path.join(__dirname, '..', 'static');
const origin = 'http://127.0.0.1:18765';
const pin = 'ab'.repeat(32);
const address = 'intendant-address-v1:' + pin + '@https://qa.example:8765';
const connected = { state: 'connected' };
const destination = {peer_id:'intendant:mac', label:'Cloud QA', origin:'https://127.0.0.1:18765', pin};
const mockPeer = {id:'intendant:mac', label:'Mac', connection_state:connected,
  link: {transport_class:'direct', url:'wss://mac.example/ws'},
  ws_url:'wss://mac.example/ws', grant:{profile:'peer-root',operations:['peer.inspect']}};

async function run() {
  const executablePath = process.env.CHROME_PATH ||
    (process.platform === 'darwin' ? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' : undefined);
  const browser = await chromium.launch({executablePath, headless:true});
  try {
    const context = await browser.newContext({ viewport: {width:1280,height:870}, serviceWorkers:'block' });
    const page = await context.newPage();
    page.setDefaultTimeout(9000);
    const errors = [], imports = [], installs = [], requests = [], polls = [], invites = [], accounts = [];
    let peerSigned = false;
    page.on('pageerror', error => { errors.push(error.message); console.error(error.message); });
    const html = fs.readFileSync(path.join(root,'app.html'),'utf8');
    const screenshot = async name => {
      if (process.env.INTENDANT_QA_DIR) await page.screenshot({path:path.join(process.env.INTENDANT_QA_DIR,name+'.png')});
    };
    // Only the tunnel to the intermediary and the local IAM fixture
    // are supplied by the test. Keep all form actions and JSON requests real.
    const fixture = [
      'window.fixtureOwner = () => {',
      '  dashboardAccessOverview = {principals:[{local:true,kind:"root_session",grant_id:"grant:root:dashboard",role_id:"role:root"}]};',
      '  renderAccountCopy();',
      '};',
      'peerDashboardControlConnectionForHost = async id => ({canUseRpc:()=>true, request:async method=>{',
      '  if (id!=="intendant:mac" || method!=="api_peers") throw Error("Wrong destination");',
      '  return '+JSON.stringify({introductions:[{peer_id:'qa',address}],peers:[{id:'qa',label:'Cloud QA',connection_state:connected}]})+';',
      '}});',
    ].join('\n');
    await page.routeWebSocket('**/*', () => {});
    await page.route('**/*', async route=>{
      const request = route.request();
      const url = new URL(request.url());
      if (url.origin !== origin) return route.abort();
      const name = url.pathname;
      if (name === '/api/hosted-control/bootstrap') return route.fulfill({status:404,body:''});
      if (name === '/app') return route.fulfill({contentType:'text/html',
        body:html.replace(/(<\/script>)(?![\s\S]*<\/script>)/, () => '\n'+fixture+'\n</script>')});
      if (/^\/wasm-(web|station)\/[a-z0-9_.]+$/.test(name)) {
        return route.fulfill({path:path.join(root,name)});
      }
      const reply = json => route.fulfill({json});
      if (name === '/.well-known/agent-card.json') return reply({
        id:'intendant:laptop',label:'Laptop',
        transports:[{type:'intendant-ws',url:'wss://laptop.example/ws'},
          {type:'intendant-ws',url:'wss://relay.example/ws',relay:true}],
        auth:{transport:{scheme:'pinned-mutual-tls',server_cert_fingerprints:[pin]}}
      });
      if (name === '/api/project-root') return reply({project_root:'/workspace/test'});
      if (name === '/api/peers') return reply({peers:[mockPeer], introductions:[], account_destinations:[destination]});
      if (name === '/api/peers/pairing/requests') return reply({requests:[
        {request_id:'generic',status:'pending',requester_label:'Guest',code:'GUEST'},
        {request_id:'personal',status:'pending',requester_label:'My Mac',code:'MATCH',requested_profile:'peer-root'},
      ]});
      if (name === '/api/peers/pairing/invite') {
        const payload = request.postDataJSON();
        invites.push(payload);
        return reply({profile:payload.profile,invite:'synthetic-private-invitation'});
      }
      if (name === '/api/peers/pairing/request-access') {
        requests.push(request.postDataJSON());
        return reply({request_id:'fixture-one',code:'112233'});
      }
      if (name === '/api/peers/pairing/request-access/poll') {
        polls.push(request.postDataJSON());
        return reply({status:'approved',card_url:'https://qa.example:8765'});
      }
      if (name === '/api/external-agents/install') {
        const body=request.postDataJSON();
        assert.equal(body.backend,'all');
        if (!body.status_only) installs.push(body);
        return reply({installs:['Codex','Claude Code','Kimi','Pi','Antigravity'].map(label=>({label,state:body.status_only?'idle':'succeeded'}))});
      }
      if (name === '/api/agent-accounts/action') {
        const msg=request.postDataJSON();
        accounts.push(msg);
        if (msg.action==='list') return reply({accounts:['codex','claude-code','kimi','pi','agy'].map(provider=>({
          provider,installed:true,signed_in:msg.destination ? peerSigned && provider==='agy' : provider==='codex', managed:false,incomplete:false
        }))});
        if (msg.action==='start' || msg.action==='poll') return reply({phase:'awaiting_code',url:'https://accounts.google.com/o/oauth2/auth'});
        if (msg.action==='cancel') return reply({phase:'cancelled'});
        if (msg.action==='code') {peerSigned=true;return reply({phase:'success'});}
        if (msg.action==='sign_out') {peerSigned=false;return reply({signed_out:true});}
      }
      if (name === '/api/agent-accounts/import') {
        imports.push(request.postDataJSON());
        return reply({saved:true});
      }
      if (name === '/api/external-agents') return reply({agents:[]});
      if (name === '/api/access/overview') return reply({principals:[{local:true,kind:'root_session',grant_id:'grant:root:dashboard',role_id:'role:root'}]});
      if (name === '/api/sessions') return reply({sessions:[]});
      return reply({});
    });
    await page.goto(origin + '/app#access/peers');
    const byId = id => page.locator('#' + id);
    await page.waitForSelector('html[data-intendant-module-alive="1"]', {state:'attached'});
    await screenshot('pairing');
    const direction = page.locator('[data-daemon-pairing-mode]');
    assert.deepEqual(await direction.allTextContents(),['Get access','Grant access']);
    await direction.last().click();
    assert.equal(await byId('daemon-request-target-url').isVisible(),false);
    assert.equal(await byId('daemon-invite-output').isVisible(),false);
    await byId('peer-my-route').waitFor();
    assert.equal(await byId('peer-my-route').inputValue(), 'intendant-address-v1:' + pin + '@https://laptop.example');
    assert.equal(await byId('peer-my-route').locator('option').count(), 1);
    const requested = id => page.locator('[data-access-request-profile="' + id + '"]');
    assert.equal(await requested('generic').inputValue(), 'read-only-display');
    assert.equal(await requested('personal').inputValue(), 'peer-root');
    const accept = page.locator('[data-access-request-action="approve"][data-request-id="personal"]');
    assert.equal(await accept.innerText(), 'Allow full control');
    const pendingFolder = page.locator('.daemon-access-request-card').filter({has:requested('personal')}).locator('.peer-grant-folder input');
    assert.equal(await pendingFolder.isVisible(), false);
    await requested('personal').selectOption('file-operator');
    await pendingFolder.fill('/workspace/restricted');
    await requested('personal').selectOption('peer-root');
    assert.equal(await pendingFolder.isVisible(), false);
    assert.equal(await pendingFolder.inputValue(), '');
    await requested('personal').selectOption('peer-operator');
    assert.equal(await accept.innerText(), 'Approve');
    await page.getByText('Create a private invitation instead',{exact:true}).click();
    assert.equal(await byId('daemon-invite-profile').inputValue(),'peer-root');
    const folder = page.locator('.daemon-add-wizard .peer-grant-folder input');
    assert.equal(await folder.isVisible(), false);
    await byId('daemon-invite-profile').selectOption('terminal-operator');
    await folder.fill('/workspace/restricted');
    await byId('daemon-invite-profile').selectOption('peer-root');
    assert.equal(await folder.isVisible(), false);
    await byId('daemon-invite-create-btn').click();
    await byId('dashboard-confirm-cancel').click();
    assert.equal(invites.length,0);
    await byId('daemon-invite-create-btn').click();
    await byId('dashboard-confirm-accept').click();
    await page.waitForFunction(()=>document.querySelector('#daemon-invite-output').value);
    assert.equal(invites[0].profile,'peer-root');
    assert.ok(!('folders' in invites[0]));
    await byId('daemon-invite-profile').selectOption('read-only-display');
    assert.equal(await byId('daemon-invite-output').inputValue(),'');
    await byId('daemon-invite-create-btn').click();
    await page.waitForFunction(()=>document.querySelector('#daemon-invite-output').value);
    assert.equal(invites[1].profile,'read-only-display');
    assert.deepEqual(invites[1].folders,[]);
    await byId('daemon-invite-profile').selectOption('file-operator');
    await folder.fill('/workspace/restricted');
    await byId('daemon-invite-create-btn').click();
    await page.waitForFunction(()=>document.querySelector('#daemon-invite-output').value);
    assert.deepEqual(invites[2].folders,['/workspace/restricted']);
    await direction.first().click();
    await byId('peer-helper-find').click();
    await byId('peer-helper-results').getByRole('button',{name:/Cloud QA/}).click();
    assert.equal(await byId('daemon-request-target-url').inputValue(),address);
    assert.equal(requests.length,0);
    await byId('daemon-request-btn').click();
    await byId('daemon-request-code').getByText(/112233/).waitFor();
    assert.equal(requests[0].target_url,address);
    assert.equal(requests[0].profile,'peer-root');
    assert.ok(!('folders' in requests[0]));
    await screenshot('pending');
    await byId('daemon-request-status').getByText(/Access granted/).waitFor();
    assert.deepEqual(polls,[{request_id:'fixture-one'}]);
    for (const width of [390,320]) {
      await page.setViewportSize({width,height:780});
      await screenshot('pairing-'+width);
      const pane=byId('access-pane-peers');
      assert.ok(await pane.evaluate(el=>el.scrollWidth<=el.clientWidth+1),'Pairing overflows at '+width);
    }
    await page.setViewportSize({width:1280,height:870});
    await page.locator('[data-access-tab="daemons"]').click();
    await screenshot('computers');
    await byId('access-grant-computer').click();
    assert.equal(await direction.last().getAttribute('aria-pressed'),'true');
    await page.evaluate(()=>{location.hash='settings/accounts';});
    await byId('settings-accounts-heading').waitFor();
    await page.evaluate(()=>window.fixtureOwner());
    await byId('account-copy').locator('summary').click();
    await byId('agent-batch-install').click();
    assert.deepEqual(installs,[{backend:'all',status_only:false}]);
    const file = (name,obj) => ({name,mimeType:'application/json',buffer:Buffer.from(JSON.stringify(obj))});
    await byId('account-copy-files').setInputFiles(file('bad.json',{OPENAI_API_KEY:'fixture'}));
    await byId('account-copy-result').getByText(/one supported login/).waitFor();
    await byId('account-copy-files').setInputFiles(
      file('auth.json',{tokens:{access_token:'example',refresh_token:'mock'},unrelated:'excluded'}));
    await byId('account-copy-review').getByText(/Codex/).waitFor();
    await byId('account-copy-files').setInputFiles(
      file('.credentials.json',{claudeAiOauth:{accessToken:'example',refreshToken:'mock'},mcpOAuth:{fixture:'excluded'}}));
    await byId('account-copy-review').getByText(/Claude/).waitFor();
    await byId('account-copy-confirm').click();
    await byId('dashboard-confirm-cancel').click();
    assert.equal(imports.length,0);
    await screenshot('accounts');
    await byId('account-copy-confirm').click();
    await byId('dashboard-confirm-accept').click();
    await byId('account-copy-result').getByText(/Saved/).waitFor();
    assert.deepEqual(imports.map(r=>r.provider),['codex','claude']);
    assert.ok(!JSON.stringify(imports).includes('excluded'));
    await byId('account-copy-target').selectOption(destination.peer_id);
    await byId('account-copy-files').setInputFiles(file('auth.json',{tokens:{access_token:'synthetic',refresh_token:'mock'},extra:'excluded'}));
    await byId('account-copy-confirm').getByText(/Cloud QA/).waitFor();
    await byId('account-copy-target').selectOption('');
    assert.equal(await byId('account-copy-confirm').isVisible(),false);
    await byId('account-copy').locator('summary').click();
    await page.locator('[data-access-tab="daemons"]').evaluate(el=>el.click());
    await page.evaluate(()=>{location.hash='access/daemons';});
    await page.getByRole('button',{name:'Copy accounts',exact:true}).first().click();
    await byId('account-copy').locator('summary').click();
    await byId('account-copy-choose').waitFor();
    await page.waitForFunction(id=>document.querySelector('#account-copy-target').value===id, destination.peer_id);
    await byId('account-copy-files').setInputFiles(file('auth.json',{tokens:{access_token:'synthetic',refresh_token:'mock'},extra:'excluded'}));
    await byId('agent-batch-install').click();
    await byId('agent-batch-status').getByText('Pi · Installed').waitFor();
    assert.deepEqual(installs[1],{backend:'all',destination,status_only:false});
    await byId('account-copy-files').setInputFiles(file('auth.json',{openrouter:{type:'api_key',key:'!not-a-static-key'}}));
    await byId('account-copy-result').getByText(/one supported login/).waitFor();
    await byId('account-copy-files').setInputFiles(file('auth.json',{openrouter:{type:'api_key',key:'sk-or-synthetic-fixture'},another:{type:'api_key', key:'never-copy'}}));
    await byId('account-copy-review').getByText(/Pi · OpenRouter/).waitFor();
    assert.ok(!(await byId('account-copy').innerText()).includes('sk-or-synthetic-fixture'));
    await byId('account-copy-confirm').click();
    await byId('dashboard-confirm-cancel').click();
    assert.equal(imports.length,2);
    await screenshot('peer-copy');
    await byId('account-copy-confirm').click();
    await byId('dashboard-confirm-accept').click();
    await byId('account-copy-result').getByText(/Saved on Cloud QA/).waitFor();
    assert.deepEqual(imports[2],{destination,selection:{provider:'codex',login:{tokens:{access_token:'synthetic',refresh_token:'mock'}}}});
    assert.deepEqual(imports[3],{destination,selection:{provider:'pi',login:{openrouter:{type:'api_key',key:'sk-or-synthetic-fixture'}}}});
    await byId('account-copy').evaluate(card=>card.openForPeer('missing-peer'));
    await byId('account-copy-destination').getByText(/Check Full control/).waitFor();
    assert.equal(await byId('account-copy-choose').isDisabled(),true);
    await page.evaluate(()=>{
      window.accountMessages = [];
      window.webkit = {messageHandlers:{accountPicker:{postMessage:async req=>{
        window.accountMessages.push(req);
        if (req.action==='available') return ['codex','pi','agy'];
        if (!window.ownerApproved) return {cancelled:true};
        return {results:{codex:'exists',pi:'saved',agy:window.rejectProfile?'not_portable':'verified'}};
      }}}};
    });
    await byId('account-copy').evaluate((card,id)=>card.openForPeer(id),destination.peer_id);
    const saved=byId('saved-account-picker');
    const pi=saved.getByRole('checkbox',{name:/Pi/});
    await pi.waitFor();
    assert.ok(!(await byId('account-copy-manual').isVisible()));
    assert.ok(!(await saved.innerText()).includes('auth.json'));
    assert.equal(await saved.getByRole('checkbox',{name:/Claude/}).count(),0);
    const remoteRow=id=>page.locator('#agent-account-list [data-agent="'+id+'"]');
    await remoteRow('agy').getByText('Signed out').waitFor().catch(async error=>{
      await screenshot('accounts-failed');
      console.error('Account fixture',await byId('agent-account-list').innerText(), accounts.map(r=>r.action));
      throw error;
    });
    assert.match(await byId('agent-account-context').innerText(),/Cloud QA/);
    await remoteRow('claude-code').getByRole('button',{name:'Sign in',exact:true}).click();
    await remoteRow('claude-code').getByRole('button',{name:'Cancel'}).click();
    await remoteRow('agy').getByRole('button',{name:'Sign in',exact:true}).click();
    const box=remoteRow('agy').getByLabel('Paste the authorization code');
    await box.fill('synthetic-code');
    assert.ok(await byId('account-copy-target').isDisabled());
    await screenshot('peer-auth');
    await remoteRow('agy').getByRole('button',{name:'Submit code'}).click();
    await remoteRow('agy').getByText('Signed in').waitFor();
    await remoteRow('agy').getByRole('button',{name:'Sign out'}).click();
    await page.getByText('Sign out of Antigravity on Cloud QA?',{exact:true}).waitFor();
    await byId('dashboard-confirm-cancel').click();
    assert.equal(accounts.filter(a=>a.action==='sign_out').length,0);
    await remoteRow('agy').getByRole('button',{name:'Sign out'}).click();
    await byId('dashboard-confirm-accept').click();
    await remoteRow('agy').getByText('Signed out').waitFor();
    for(const action of accounts.filter(a=>a.action!=='list')) assert.deepEqual(action.destination,destination);
    const flow=accounts.find(a=>a.action==='start' && a.provider==='agy').flow;
    assert.equal(accounts.find(a=>a.action==='code').flow,flow);
    assert.ok(await byId('saved-account-send').isDisabled());
    await pi.check();
    await screenshot('account-names');
    await byId('saved-account-send').click();
    await byId('saved-account-result').getByText(/Cancelled/).waitFor();
    assert.deepEqual((await page.evaluate(()=>window.accountMessages)).at(-1),
      {action:'copy',destination,accounts:['pi']});
    await page.evaluate(()=>{window.ownerApproved=true;});
    await byId('saved-accounts-all').click();
    await byId('saved-account-send').click();
    await byId('saved-account-result').getByText(/Copied to Cloud QA/).waitFor();
    assert.match(await byId('saved-account-result').innerText(),/Skipped/);
    assert.deepEqual((await page.evaluate(()=>window.accountMessages)).at(-1),
      {action:'copy',destination,accounts:['codex','pi','agy']});
    await byId('saved-account-result').getByText(/Antigravity · Copied and verified on Cloud QA/).waitFor();
    assert.ok(await byId('saved-account-send').isDisabled());
    await page.evaluate(()=>{window.rejectProfile=true;});
    await saved.getByRole('checkbox',{name:'Antigravity'}).check();
    await byId('saved-account-send').click();
    await byId('saved-account-result').getByText(/Antigravity · .*Nothing was saved/).waitFor();
    assert.deepEqual((await page.evaluate(()=>window.accountMessages)).at(-1),
      {action:'copy',destination,accounts:['agy']});
    assert.equal(imports.length,4,'Native copy must not submit credentials through JavaScript');
    await byId('account-copy-target').selectOption('');
    assert.ok(!await saved.isVisible());
    await remoteRow('codex').getByText('Signed in').waitFor();
    await byId('account-copy-target').selectOption(destination.peer_id);
    await pi.waitFor();
    assert.equal(await pi.isChecked(),false);
    for (const width of [390,320]) {
      await page.setViewportSize({width,height:800});
      assert.ok(await saved.evaluate(el=>el.scrollWidth<=el.clientWidth+1),'Account choices overflow at '+width);
      assert.ok(await byId('account-copy').evaluate(el=>el.scrollWidth<=el.clientWidth+1),'Account controls overflow at '+width);
      await screenshot('agents-'+width);
    }
    assert.deepEqual(errors,[]);
    console.log('Personal and generic permissions, invitation consent, introductions, automatic checks, responsive widths and account import passed.');
  } finally {
    await browser.close();
  }
}
run().catch(error=>{console.error(error);process.exitCode=1;});
