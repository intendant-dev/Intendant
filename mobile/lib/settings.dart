import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';
import 'package:url_launcher/url_launcher.dart';

import 'kit.dart';
import 'pairing.dart';
import 'remote.dart';
import 'workspace.dart';

const _agents = {
  'agy': (label: 'Antigravity', cli: 'agy', mode: 'google'),
  'pi': (label: 'Pi', cli: 'pi', mode: 'terminal'),
  'codex': (label: 'Codex', cli: 'codex', mode: 'chatgpt'),
  'claude': (label: 'Claude Code', cli: 'claude-code', mode: 'claudeai'),
  'kimi': (label: 'Kimi Code', cli: 'kimi', mode: 'kimi-code'),
};

// External sign-in stays in the system browser. Never hand a dashboard
// credential, local URL, or unrecognized provider link to another app.
Uri? providerLink(String provider, String raw) {
  final url = Uri.tryParse(raw);
  if (url == null ||
      url.scheme != 'https' ||
      url.port != 443 ||
      url.userInfo.isNotEmpty) {
    return null;
  }
  bool isDomain(String base) => url.host == base || url.host.endsWith('.$base');
  final valid = switch (provider) {
    'agy' =>
      url.host == 'accounts.google.com' &&
          const {'/o/oauth2/auth', '/o/oauth2/v2/auth'}.contains(url.path) &&
          url.fragment.isEmpty &&
          url.queryParametersAll['redirect_uri']?.length == 1 &&
          url.queryParameters['redirect_uri'] ==
              'https://antigravity.google/oauth-callback' &&
          url.queryParameters['response_type'] == 'code' &&
          url.queryParameters['code_challenge_method'] == 'S256' &&
          [
            'client_id',
            'state',
            'code_challenge',
          ].every((k) => url.queryParameters[k]?.isNotEmpty == true),
    'codex' => url.host == 'auth.openai.com',
    'claude' =>
      ['claude.com', 'claude.ai', 'anthropic.com'].any(isDomain) &&
          url.path.contains('oauth'),
    'kimi' =>
      isDomain('auth.kimi.com') ||
          (const {'kimi.com', 'www.kimi.com'}.contains(url.host) &&
              url.path.replaceFirst(RegExp(r'/$'), '') ==
                  '/code/authorize_device'),
    _ => false,
  };
  return valid ? url : null;
}

void _open(BuildContext context, Computer computer, String route) {
  Navigator.push(
    context,
    MaterialPageRoute(builder: (_) => Workspace(computer, route: route)),
  );
}

class ComputerSettings extends StatefulWidget {
  const ComputerSettings(this.remote, {super.key, this.embedded = false});
  final Remote remote;
  Computer get computer => remote.computer;
  final bool embedded;
  @override
  State<ComputerSettings> createState() => _SettingsState();
}

class _SettingsState extends State<ComputerSettings> {
  late Future<Map<String, Json>> agents;
  @override
  void initState() {
    super.initState();
    agents = availability();
  }

  Future<Map<String, Json>> availability() async {
    final result = <String, Json>{};
    final data = await widget.remote.get('/api/external-agents', {
      'refresh': 'true',
    });
    for (final row in (data['external_agents'] as List).whereType<Json>()) {
      result[field(row, 'id')] = Json.of(row);
    }
    final agy = result['agy'];
    if (agy != null && agy['installed'] == true) {
      try {
        final status = await widget.remote.get('/api/agy-auth/status');
        agy['local_login'] = status['logged_in'];
        agy['phase'] = status['phase'];
      } on PhoneError {
        agy['unsupported'] = true;
      } catch (_) {
        agy['local_login'] = null;
      }
    }
    return result;
  }

  Future<void> agent(String key, Json? info) async {
    if (info?['installed'] == false) {
      _open(context, widget.computer, 'settings/accounts');
      return;
    }
    if (key == 'pi' ||
        info?['unsupported'] == true ||
        !_agents.containsKey(key)) {
      await showModalBottomSheet<void>(
        context: context,
        useSafeArea: true,
        showDragHandle: true,
        builder: (context) => SafeArea(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(22, 0, 22, 24),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text(
                  labelFor(key),
                  style: Theme.of(context).textTheme.titleLarge,
                ),
                const SizedBox(height: 12),
                Text(
                  key == 'pi'
                      ? 'Open a shell on this computer, run pi and enter /login to choose your provider.'
                      : key == 'agy'
                      ? 'Couldn’t reach Antigravity sign-in. Refresh the connection or update the computer. In Terminal you can also run agy login --no-browser.'
                      : 'Manage this account using its command-line app on this computer.',
                ),
                const SizedBox(height: 18),
                FilledButton.icon(
                  onPressed: () {
                    Navigator.pop(context);
                    _open(this.context, widget.computer, 'terminal/shell');
                  },
                  icon: const Icon(Icons.terminal_rounded),
                  label: const Text('Open Terminal'),
                ),
              ],
            ),
          ),
        ),
      );
    } else {
      await Navigator.push(
        context,
        MaterialPageRoute(builder: (_) => _SignIn(widget.computer, key)),
      );
    }
    if (mounted) setState(() => agents = availability());
  }

  @override
  Widget build(BuildContext context) {
    final host = widget.computer;
    final body = RefreshIndicator(
      onRefresh: () async {
        setState(() => agents = availability());
        try {
          await agents;
        } catch (_) {
          /* Render the retry state below. */
        }
      },
      child: ListView(
        key: const PageStorageKey('settings'),
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.fromLTRB(18, 0, 18, 32),
        children: [
          BlockTitle(
            'Agent accounts',
            link: 'Refresh',
            onTap: () => setState(() => agents = availability()),
          ),
          FutureBuilder<Map<String, Json>>(
            future: agents,
            builder: (context, snapshot) {
              if (snapshot.hasError) {
                return Quiet(
                  Icons.cloud_off_outlined,
                  'Accounts unavailable',
                  'Reconnect to ${host.label} and try again.',
                  action: TextButton(
                    onPressed: () => setState(() => agents = availability()),
                    child: const Text('Retry'),
                  ),
                );
              }
              final data = snapshot.data;
              return Group([
                for (final entry in _agents.entries)
                  _AccountRow(
                    entry.value.label,
                    data?[entry.value.cli],
                    () => agent(entry.key, data?[entry.value.cli]),
                    loaded: data != null,
                  ),
                if (data != null)
                  for (final entry in data.entries)
                    if (!_agents.values.any((a) => a.cli == entry.key))
                      _AccountRow(
                        field(entry.value, 'label').isEmpty
                            ? entry.key
                            : field(entry.value, 'label'),
                        entry.value,
                        () => agent(entry.key, entry.value),
                        loaded: true,
                      ),
              ]);
            },
          ),
          const Padding(
            padding: EdgeInsets.fromLTRB(4, 10, 0, 0),
            child: Text(
              'Account changes apply to this computer. Running sessions keep their current login until reloaded.',
              style: TextStyle(color: pale, height: 1.4, fontSize: 13),
            ),
          ),
          for (final group in const {
            'Agents and models': [
              (Icons.key_outlined, 'Models & API keys', 'settings/providers'),
              (Icons.rule_rounded, 'Autonomy & approvals', 'settings/autonomy'),
              (Icons.mouse_outlined, 'Computer use', 'settings/computer'),
              (Icons.mic_none, 'Presence & voice', 'settings/presence'),
            ],
            'Access and security': [
              (Icons.devices_rounded, 'People & devices', 'access/people'),
              (Icons.hub_outlined, 'Connected computers', 'access/daemons'),
              (Icons.shield_outlined, 'Security', 'settings/security'),
              (Icons.lock_outline, 'Vault', 'vault'),
              (
                Icons.monitor_heart_outlined,
                'Connection diagnostics',
                'access/diagnostics',
              ),
              (
                Icons.admin_panel_settings_outlined,
                'Roles & policies',
                'access/advanced',
              ),
            ],
            'Dashboard': [
              (Icons.palette_outlined, 'Appearance', 'settings/appearance'),
              (Icons.tune, 'Advanced settings', 'settings/advanced'),
              (
                Icons.manage_accounts_outlined,
                'Account tools & installation',
                'settings/accounts',
              ),
            ],
          }.entries) ...[
            BlockTitle(group.key),
            Group([
              for (final item in group.value)
                LinkRow(
                  item.$1,
                  item.$2,
                  () => pushPage(
                    context,
                    Workspace(host, route: item.$3, title: item.$2),
                  ),
                  tint: group.key.startsWith('Access') ? mint : lilac,
                ),
            ]),
          ],
        ],
      ),
    );
    if (widget.embedded) return body;
    return Scaffold(
      appBar: AppBar(title: const Text('Settings')),
      body: SafeArea(child: body),
    );
  }
}

class _AccountRow extends StatelessWidget {
  const _AccountRow(this.label, this.info, this.open, {required this.loaded});
  final bool loaded;
  final String label;
  final Json? info;
  final VoidCallback open;
  @override
  Widget build(BuildContext context) {
    final row = info;
    final status = row == null
        ? (loaded ? 'Unavailable on this computer' : 'Checking…')
        : row['installed'] == false
        ? 'Install on computer'
        : row['unsupported'] == true
        ? 'Check connection'
        : row['login_incomplete'] == true
        ? 'Finish setup'
        : row['leased'] == true
        ? 'Using a temporary credential'
        : row['local_login'] == true
        ? (row['id'] == 'agy' ? 'Signed in' : 'Login found')
        : row['local_login'] == null
        ? 'Manage account'
        : 'Sign in';
    return ListTile(
      contentPadding: const EdgeInsets.symmetric(horizontal: 14, vertical: 3),
      leading: AgentMark(info == null ? label : field(info!, 'id')),
      title: Text(label, style: const TextStyle(fontWeight: FontWeight.w600)),
      subtitle: Text(
        status,
        style: TextStyle(
          color: row?['local_login'] == true ? mint : pale,
          fontSize: 13,
        ),
      ),
      trailing: const Icon(Icons.chevron_right),
      enabled: row != null,
      onTap: open,
    );
  }
}

class _SignIn extends StatefulWidget {
  const _SignIn(this.host, this.provider);
  final Computer host;
  final String provider;
  @override
  State<_SignIn> createState() => _SignInState();
}

class _SignInState extends State<_SignIn> {
  late final HttpClient client;
  late final AppLifecycleListener lifecycle;
  final code = TextEditingController();
  Timer? timer;
  Json? status;
  String? error;
  bool busy = false;
  bool active = true;
  String get provider => widget.provider;
  String get phase => status?['phase'] as String? ?? '';
  bool get pending => const {
    'starting',
    'awaiting_browser',
    'awaiting_code',
    'awaiting_user',
    'verifying',
  }.contains(phase);
  @override
  void initState() {
    super.initState();
    client = pinnedClient(widget.host);
    lifecycle = AppLifecycleListener(
      onPause: () {
        active = false;
        timer?.cancel();
      },
      onResume: () {
        active = true;
        update();
      },
    );
    update();
  }

  @override
  void dispose() {
    timer?.cancel();
    lifecycle.dispose();
    client.close(force: true);
    code.dispose();
    super.dispose();
  }

  // Polling reads are retryable. Start, code submission and cancel are
  // explicit actions and are never replayed across a network interruption.
  Future<void> update([String? action]) async {
    if (busy || !mounted || !active) return;
    timer?.cancel();
    busy = true;
    if (action != null) setState(() => error = null);
    Uri endpoint(String verb) =>
        widget.host.origin.replace(path: '/api/$provider-auth/$verb');
    try {
      if (action != null) {
        final request = await client.postUrl(endpoint(action));
        request.followRedirects = false;
        request.headers.contentType = ContentType.json;
        request.headers.set('origin', widget.host.origin.origin);
        final bytes = utf8.encode(
          jsonEncode({
            if (action == 'start') 'mode': _agents[provider]!.mode,
            if (action == 'code') 'code': code.text.trim(),
          }),
        );
        request.contentLength = bytes.length;
        request.add(bytes);
        final response = await request.close().timeout(networkTimeout);
        await response.drain<void>().timeout(networkTimeout);
        if (response.statusCode < 200 || response.statusCode >= 300) {
          throw const PhoneError(
            'The computer refused this action. Refresh to check sign-in status.',
          );
        }
        code.clear();
      }
      final data = await readJson(client, endpoint('status'));
      if (!mounted) return;
      setState(() {
        status = data as Json;
        error = null;
      });
    } catch (e) {
      if (mounted) setState(() => error = describeFailure(e));
    } finally {
      busy = false;
      if (mounted && active && error == null && pending) {
        timer = Timer(const Duration(seconds: 2), update);
      }
    }
  }

  Future<void> openLink(Uri link) async {
    try {
      if (await launchUrl(link, mode: LaunchMode.externalApplication)) return;
    } catch (_) {
      /* Leave the login visible and retryable. */
    }
    if (mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('Couldn’t open the browser.')),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    final name = _agents[provider]!.label;
    final data = status ?? {};
    final link = providerLink(provider, field(data, 'url'));
    final userCode = field(data, 'user_code');
    final other = field(data, 'busy_with');
    return Scaffold(
      appBar: AppBar(title: Text(name)),
      body: SafeArea(
        child: ListView(
          padding: const EdgeInsets.fromLTRB(22, 10, 22, 30),
          children: [
            Text(
              widget.host.label,
              style: Theme.of(context).textTheme.titleLarge,
            ),
            const SizedBox(height: 16),
            if (error != null) ...[
              Text(error!),
              TextButton(
                onPressed: () => update(),
                child: const Text('Refresh status'),
              ),
            ] else if (status == null)
              const LinearProgressIndicator()
            else if (other.isNotEmpty) ...[
              Text(
                'Finish signing in to ${_agents[other]?.label ?? other} first.',
              ),
              TextButton(
                onPressed: () => update(),
                child: const Text('Refresh status'),
              ),
            ] else if (!pending) ...[
              if (phase == 'success' || data['logged_in'] == true)
                const ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: Icon(Icons.check_circle_outline),
                  title: Text('Signed in'),
                  subtitle: Text('New sessions will use this account.'),
                ),
              if (phase == 'failed' || phase == 'timed_out')
                const Text('Sign-in didn’t finish. You can try again.'),
              Text(
                'Signing in changes the $name account for this computer. Running sessions keep their current account until reloaded.',
                style: const TextStyle(height: 1.5),
              ),
              const SizedBox(height: 18),
              FilledButton(
                onPressed: busy ? null : () => update('start'),
                child: Text(
                  phase == 'success' || data['logged_in'] == true
                      ? 'Switch account'
                      : 'Sign in to $name',
                ),
              ),
              TextButton(
                onPressed: () =>
                    _open(context, widget.host, 'settings/accounts'),
                child: const Text('Manage sessions in dashboard'),
              ),
            ] else ...[
              if (phase == 'starting' || phase == 'verifying') ...[
                const LinearProgressIndicator(),
                const SizedBox(height: 18),
                Text(
                  phase == 'starting'
                      ? 'Preparing sign-in…'
                      : 'Verifying with $name…',
                ),
              ] else ...[
                if (userCode.isNotEmpty) ...[
                  const Text('Enter this code on the provider’s sign-in page.'),
                  const SizedBox(height: 12),
                  SelectableText(
                    userCode,
                    style: Theme.of(context).textTheme.headlineMedium,
                  ),
                  const SizedBox(height: 18),
                ],
                if (link != null)
                  FilledButton(
                    onPressed: () => openLink(link),
                    child: Text('Open ${link.host}'),
                  )
                else
                  const Text(
                    'Waiting for the computer to send a verified link…',
                  ),
                if ((provider == 'claude' || provider == 'agy') &&
                    link != null) ...[
                  const SizedBox(height: 18),
                  TextField(
                    controller: code,
                    obscureText: true,
                    autocorrect: false,
                    enableSuggestions: false,
                    inputFormatters: [LengthLimitingTextInputFormatter(512)],
                    decoration: InputDecoration(labelText: 'Code from $name'),
                  ),
                  TextButton(
                    onPressed: busy
                        ? null
                        : () {
                            if (code.text.trim().isNotEmpty) update('code');
                          },
                    child: const Text('Submit code'),
                  ),
                ],
              ],
              TextButton(
                onPressed: busy ? null : () => update('cancel'),
                child: const Text('Cancel sign-in'),
              ),
            ],
          ],
        ),
      ),
    );
  }
}
