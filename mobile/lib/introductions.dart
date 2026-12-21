import 'package:material_ui/material_ui.dart';

import 'pairing.dart';
import 'remote.dart';

class Introduction {
  final String peerId, address, pin, label, origin;
  const Introduction._(
    this.peerId,
    this.address,
    this.pin,
    this.label,
    this.origin,
  );

  static List<Introduction> read(Json reply, Set<String> pairedPins) {
    final contacts = reply['introductions'];
    final peers = reply['peers'];
    if (contacts is! List || peers is! List) return [];
    final names = {
      for (final peer in peers.whereType<Json>())
        if (peer['connection_state'] is Json &&
            peer['connection_state']['state'] == 'connected')
          field(peer, 'id'): field(peer, 'label'),
    };
    final choices = <Introduction>[];
    final seen = {...pairedPins};
    for (final item in contacts.whereType<Json>()) {
      final id = field(item, 'peer_id');
      final address = field(item, 'address');
      final match = RegExp(
        r'^intendant-address-v1:([a-f0-9]{64})@(https://[^\s@?#/]{1,312})$',
      ).firstMatch(address);
      if (match == null || id.isEmpty || !names.containsKey(id)) continue;
      final origin = match[2]!;
      final uri = Uri.tryParse(origin);
      if (uri == null ||
          uri.host.isEmpty ||
          uri.origin != origin ||
          !seen.add(match[1]!)) {
        continue;
      }
      choices.add(Introduction._(id, address, match[1]!, names[id]!, origin));
    }
    return choices;
  }

  Invite verify(Json response) {
    final result = Invite.parse(field(response, 'invitation'));
    if (pin != result.pin) {
      throw const PhoneError(
        'This invitation is for a different computer. Ask for a new one.',
      );
    }
    return result;
  }
}

class Introductions extends StatefulWidget {
  final List<Remote> helpers;
  const Introductions({required this.helpers, super.key});
  @override
  State<Introductions> createState() => _IntroductionsState();
}

class _IntroductionsState extends State<Introductions> {
  Remote? helper;
  List<Introduction> choices = [];
  bool busy = false;
  String? message;

  Future<void> find(Remote remote) async {
    if (busy) return;
    setState(() {
      helper = remote;
      choices = [];
      message = null;
      busy = true;
    });
    try {
      final targets = await remote.get('/api/peers');
      if (!mounted) return;
      choices = Introduction.read(
        targets,
        widget.helpers.map((r) => r.computer.pin).toSet(),
      );
      if (choices.isEmpty) message = 'No new direct connections. You can also scan the code on the other computer.';
    } catch (_) {
      message = 'Couldn’t list connections. Reconnect and try again.';
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  Future<void> collect(Introduction choice) async {
    final via = helper;
    if (via == null || busy) return;
    setState(() {
      busy = true;
      message = null;
    });
    try {
      final reply = await via.post('/api/access/phone/introduction', {
        'peer_id': choice.peerId,
        'address': choice.address,
      });
      if (!mounted) return;
      final invite = choice.verify(reply);
      Navigator.pop(context, invite);
    } catch (_) {
      if (mounted) {
        setState(() {
          busy = false;
          message =
              'No matching invitation. On the computer you want to add, open Access → Pair phone and share a new invitation through ${via.computer.label}.';
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: const Text('Find a computer')),
    body: SafeArea(
      child: ListView(
        padding: const EdgeInsets.all(20),
        children: [
          const Text(
            'Choose a computer you already control to see its direct connections.',
          ),
          const SizedBox(height: 12),
          for (final remote in widget.helpers)
            ListTile(
              enabled: !busy,
              leading: const Icon(Icons.devices_rounded),
              title: Text(remote.computer.label),
              subtitle: Text(remote.computer.ip),
              selected: helper == remote,
              trailing: const Icon(Icons.chevron_right),
              onTap: () => find(remote),
            ),
          if (busy) const LinearProgressIndicator(),
          if (choices.isNotEmpty) ...[
            const Divider(height: 32),
            Text(
              'On the computer you want to add, open Access → Pair phone → Pair through another computer. Share through ${helper!.computer.label}.',
            ),
            const SizedBox(height: 10),
            const Text(
              'After you select a computer, confirm the six digits there to give this phone full control.',
            ),
            for (final item in choices)
              Card(
                child: ListTile(
                  enabled: !busy,
                  title: Text(item.label),
                  subtitle: Text(item.origin),
                  trailing: const Icon(Icons.add_link),
                  onTap: () => collect(item),
                ),
              ),
          ],
          if (message != null)
            Padding(
              padding: const EdgeInsets.all(16),
              child: Text(message!, textAlign: TextAlign.center),
            ),
        ],
      ),
    ),
  );
}
