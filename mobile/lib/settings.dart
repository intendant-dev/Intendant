import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';
import 'package:url_launcher/url_launcher.dart';

import 'pairing.dart';
import 'remote.dart';
import 'workspace.dart';

const _agents = {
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
  const ComputerSettings(this.computer, {super.key});
  final Computer computer;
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
    final client = pinnedClient(widget.computer);
    try {
      final data = await readJson(
        client,
        widget.computer.origin.replace(
          path: '/api/external-agents',
          queryParameters: {'refresh': 'true'},
        ),
      );
      final rows = data['external_agents'] as List;
      return {
        for (final entry in rows.whereType<Json>()) field(entry, 'id'): entry,
      };
    } finally {
      client.close(force: true);
    }
  }

  Future<void> agent(String key, Json? info) async {
    if (info?['installed'] == false) {
      _open(context, widget.computer, 'settings/accounts');
      return;
    }
    await Navigator.push(
      context,
      MaterialPageRoute(builder: (_) => _SignIn(widget.computer, key)),
    );
    if (mounted) setState(() => agents = availability());
  }

  @override
  Widget build(BuildContext context) {
    final host = widget.computer;
    return Scaffold(
      appBar: AppBar(title: const Text('Settings')),
      body: SafeArea(
        child: ListView(
          padding: const EdgeInsets.fromLTRB(18, 4, 18, 24),
          children: [
            Text(host.label, style: Theme.of(context).textTheme.titleLarge),
            const SizedBox(height: 18),
            const _Section('Agent accounts'),
            FutureBuilder<Map<String, Json>>(
              future: agents,
              builder: (context, snapshot) {
                if (snapshot.hasError) {
                  return ListTile(
                    title: const Text('Couldn’t read account status'),
                    trailing: TextButton(
                      onPressed: () => setState(() => agents = availability()),
                      child: const Text('Retry'),
                    ),
                  );
                }
                return Column(
                  children: [
                    for (final entry in _agents.entries)
                      _AccountRow(
                        entry.value.label,
                        snapshot.data?[entry.value.cli],
                        () => agent(entry.key, snapshot.data?[entry.value.cli]),
                      ),
                  ],
                );
              },
            ),
            const SizedBox(height: 18),
            const _Section('Computer'),
            for (final item in const [
              (Icons.key_outlined, 'Models & API keys', 'settings/providers'),
              (Icons.rule_rounded, 'Autonomy & approvals', 'settings/autonomy'),
              (Icons.shield_outlined, 'Security', 'settings/security'),
              (Icons.mouse_outlined, 'Computer use', 'settings/computer'),
              (Icons.mic_none, 'Presence & voice', 'settings/presence'),
              (
                Icons.devices_rounded,
                'Paired devices & access',
                'access/people',
              ),
              (Icons.lock_outline, 'Vault', 'vault'),
            ])
              ListTile(
                contentPadding: EdgeInsets.zero,
                leading: Icon(item.$1),
                title: Text(item.$2),
                trailing: const Icon(Icons.open_in_new, size: 18),
                onTap: () => _open(context, host, item.$3),
              ),
            const Text(
              'Computer controls open in the full dashboard.',
              style: TextStyle(color: Color(0xffa7aebe)),
            ),
          ],
        ),
      ),
    );
  }
}

class _Section extends StatelessWidget {
  const _Section(this.title);
  final String title;
  @override
  Widget build(BuildContext context) => Text(
    title,
    style: TextStyle(
      color: Theme.of(context).colorScheme.primary,
      fontSize: 16,
      fontWeight: FontWeight.w700,
    ),
  );
}

class _AccountRow extends StatelessWidget {
  const _AccountRow(this.label, this.info, this.open);
  final String label;
  final Json? info;
  final VoidCallback open;
  @override
  Widget build(BuildContext context) {
    final row = info;
    final status = row == null
        ? 'Checking…'
        : row['installed'] == false
        ? 'Install on computer'
        : row['login_incomplete'] == true
        ? 'Finish setup'
        : row['leased'] == true
        ? 'Using a temporary credential'
        : row['local_login'] == true
        ? 'Login found on computer'
        : 'Sign in';
    return ListTile(
      contentPadding: EdgeInsets.zero,
      title: Text(label),
      subtitle: Text(status),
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
              if (phase == 'success')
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
                  phase == 'success' ? 'Sign in again' : 'Sign in to $name',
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
                if (provider == 'claude' && link != null) ...[
                  const SizedBox(height: 18),
                  TextField(
                    controller: code,
                    obscureText: true,
                    autocorrect: false,
                    enableSuggestions: false,
                    inputFormatters: [LengthLimitingTextInputFormatter(4096)],
                    decoration: const InputDecoration(
                      labelText: 'Code from Claude',
                    ),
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
