import 'dart:async';
import 'dart:convert';

import 'package:material_ui/material_ui.dart';
import 'package:flutter/services.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:mobile_scanner/mobile_scanner.dart';
import 'package:permission_handler/permission_handler.dart';

import 'introductions.dart';
import 'pairing.dart';
import 'remote.dart';
import 'sessions.dart';

const bg = Color(0xff0b0c10);
const panel = Color(0xff161922);
const iris = Color(0xffa6aeff);
const muted = Color(0xffa7aebe);
const store = FlutterSecureStorage(
  iOptions: IOSOptions(
    accessibility: KeychainAccessibility.unlocked_this_device,
  ),
);

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(const Intendant());
}

class Intendant extends StatelessWidget {
  const Intendant({super.key, this.home = const Computers()});
  final Widget home;

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'Intendant',
      debugShowCheckedModeBanner: false,
      theme: ThemeData(
        colorScheme: ColorScheme.fromSeed(
          seedColor: iris,
          brightness: Brightness.dark,
          primary: iris,
          surface: panel,
          onPrimary: bg,
        ),
        scaffoldBackgroundColor: bg,
        inputDecorationTheme: const InputDecorationTheme(
          filled: true,
          fillColor: panel,
          border: OutlineInputBorder(
            borderSide: BorderSide.none,
            borderRadius: BorderRadius.all(Radius.circular(15)),
          ),
          contentPadding: EdgeInsets.symmetric(horizontal: 16, vertical: 15),
        ),
        navigationBarTheme: NavigationBarThemeData(
          labelTextStyle: WidgetStateProperty.resolveWith(
            (states) => TextStyle(
              fontSize: 11.5,
              fontWeight: FontWeight.w600,
              color: states.contains(WidgetState.selected) ? iris : muted,
            ),
          ),
        ),
        appBarTheme: const AppBarTheme(
          backgroundColor: bg,
          scrolledUnderElevation: 0,
        ),
        filledButtonTheme: FilledButtonThemeData(
          style: FilledButton.styleFrom(
            minimumSize: const Size(0, 54),
            shape: RoundedRectangleBorder(
              borderRadius: BorderRadius.circular(15),
            ),
            textStyle: Theme.of(context).textTheme.labelLarge
                ?.copyWith(fontSize: 16, fontWeight: FontWeight.w700),
          ),
        ),
      ),
      home: home,
    );
  }
}

class Computers extends StatefulWidget {
  const Computers({super.key});
  @override
  State<Computers> createState() => _ComputersState();
}

class _ComputersState extends State<Computers> {
  List<Computer>? hosts;
  final remotes = <String, Remote>{};
  late final AppLifecycleListener lifecycle;
  @override
  void dispose() {
    lifecycle.dispose();
    for (final connection in remotes.values) {
      connection.dispose();
    }
    super.dispose();
  }

  String? error;
  bool firstLoad = true;
  @override
  void initState() {
    super.initState();
    lifecycle = AppLifecycleListener(
      onPause: () {
        for (final r in remotes.values) {
          r.pause();
        }
      },
      onResume: () {
        for (final r in remotes.values) {
          if (!r.connected) unawaited(r.connect());
        }
      },
    );
    load();
  }

  Future<void> load() async {
    try {
      final all = await store.readAll();
      final items =
          all.entries
              .where((e) => e.key.startsWith('phone.'))
              .map((e) => Computer.fromJson(jsonDecode(e.value)))
              .toList()
            ..sort((a, b) => a.label.compareTo(b.label));
      if (!mounted) return;
      remotes.removeWhere((key, value) {
        if (items.any((c) => c.fingerprint == key)) return false;
        value.dispose();
        return true;
      });
      for (final item in items) {
        remotes.putIfAbsent(item.fingerprint, () => Remote(item)..connect());
      }
      setState(() {
        hosts = items;
        error = null;
      });
      if (firstLoad && items.length == 1) {
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted && ModalRoute.of(context)?.isCurrent == true) {
            unawaited(open(items.single));
          }
        });
      }
      firstLoad = false;
    } catch (_) {
      if (mounted) {
        setState(() => error = 'Unlock your device to read saved computers.');
      }
    }
  }

  Future<void> open(Computer computer) async {
    await Navigator.of(context).push(
      MaterialPageRoute(
        builder: (_) => Sessions(remotes[computer.fingerprint]!),
      ),
    );
  }

  Future<void> findThroughComputer() async {
    final invite = await Navigator.of(context).push<Invite>(
      MaterialPageRoute(
        builder: (_) => Introductions(helpers: remotes.values.toList()),
      ),
    );
    if (invite != null && mounted) await pair(invite);
  }

  Future<void> pair([Invite? invite]) async {
    final computer = await Navigator.of(context).push<Computer>(
      MaterialPageRoute(
        builder: (_) => Scan(invite: invite),
        fullscreenDialog: true,
      ),
    );
    await load();
    if (computer != null && mounted) await open(computer);
  }

  Future<void> details(Computer computer) async {
    final remove = await showModalBottomSheet<bool>(
      context: context,
      useSafeArea: true,
      showDragHandle: true,
      builder: (context) => Padding(
        padding: const EdgeInsets.fromLTRB(24, 0, 24, 32),
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Text(
                computer.label,
                style: Theme.of(context).textTheme.headlineSmall,
              ),
              const SizedBox(height: 10),
              Text('Full control  ·  ${computer.ip}'),
              const SizedBox(height: 8),
              Text(
                computer.relay == null
                    ? 'Direct connection only. Pair again with Connect enabled to use the relay.'
                    : 'Connect is available when away from this network.',
              ),
              const SizedBox(height: 20),
              const Text('Phone certificate', style: TextStyle(color: muted)),
              SelectableText(
                computer.fingerprint,
                style: const TextStyle(fontFamily: 'monospace', fontSize: 13),
              ),
              const SizedBox(height: 24),
              const Text(
                'Forgetting removes this key from the phone. To revoke access on the computer, go to Access → People & Devices.',
                style: TextStyle(color: muted, height: 1.45),
              ),
              const SizedBox(height: 16),
              OutlinedButton(
                onPressed: () => Navigator.pop(context, true),
                child: const Text('Forget this computer'),
              ),
            ],
          ),
        ),
      ),
    );
    if (remove == true) {
      try {
        await store.delete(key: 'phone.${computer.fingerprint}');
        await load();
      } catch (_) {
        if (mounted) {
          setState(
            () => error =
                'Couldn’t remove the saved key. Unlock your phone and retry.',
          );
        }
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final items = hosts ?? [];
    final empty = hosts != null && items.isEmpty;
    return Scaffold(
      body: SafeArea(
        child: Center(
          child: ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 540),
            child: Padding(
              padding: const EdgeInsets.fromLTRB(24, 20, 24, 22),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  Row(
                    children: [
                      ClipRRect(
                        borderRadius: BorderRadius.circular(10),
                        child: Image.asset(
                          'assets/intendant.png',
                          width: 38,
                          height: 38,
                        ),
                      ),
                      const SizedBox(width: 10),
                      const Text(
                        'Intendant',
                        style: TextStyle(
                          fontSize: 22,
                          fontWeight: FontWeight.w700,
                          letterSpacing: -.6,
                        ),
                      ),
                    ],
                  ),
                  if (error != null)
                    Expanded(
                      child: Center(
                        child: Column(
                          mainAxisSize: MainAxisSize.min,
                          children: [
                            Text(error!, textAlign: TextAlign.center),
                            TextButton(
                              onPressed: load,
                              child: const Text('Try again'),
                            ),
                          ],
                        ),
                      ),
                    )
                  else if (hosts == null)
                    const Expanded(
                      child: Center(child: CircularProgressIndicator()),
                    )
                  else if (empty)
                    Expanded(
                      child: LayoutBuilder(
                        builder: (context, size) => SingleChildScrollView(
                          child: ConstrainedBox(
                            constraints: BoxConstraints(
                              minHeight: size.maxHeight,
                            ),
                            child: const Column(
                              mainAxisAlignment: MainAxisAlignment.center,
                              crossAxisAlignment: CrossAxisAlignment.start,
                              children: [
                                SizedBox(height: 32),
                                _PairIllustration(),
                                SizedBox(height: 30),
                                Text(
                                  'Connect your computer',
                                  style: TextStyle(
                                    fontSize: 33,
                                    height: 1.07,
                                    letterSpacing: -1,
                                    fontWeight: FontWeight.w700,
                                  ),
                                ),
                                SizedBox(height: 14),
                                Text(
                                  'Follow sessions, approve actions and control your workspace from your phone.',
                                  style: TextStyle(
                                    color: muted,
                                    fontSize: 17,
                                    height: 1.45,
                                  ),
                                ),
                                SizedBox(height: 26),
                                _Step(
                                  '1',
                                  'On your computer, open Intendant and go to Access → Pair phone.',
                                ),
                                SizedBox(height: 16),
                                _Step(
                                  '2',
                                  'Scan the QR code, then enter the six digits on your computer.',
                                ),
                                SizedBox(height: 32),
                              ],
                            ),
                          ),
                        ),
                      ),
                    )
                  else
                    Expanded(
                      child: ListView(
                        children: [
                          const SizedBox(height: 42),
                          const Text(
                            'Computers',
                            style: TextStyle(
                              fontSize: 32,
                              fontWeight: FontWeight.bold,
                              letterSpacing: -1,
                            ),
                          ),
                          const SizedBox(height: 18),
                          for (final item in items)
                            ComputerCard(
                              remote: remotes[item.fingerprint]!,
                              open: () => open(item),
                              details: () => details(item),
                            ),
                        ],
                      ),
                    ),
                  if (hosts != null && error == null) ...[
                    if (!empty)
                      TextButton.icon(
                        onPressed: findThroughComputer,
                        icon: const Icon(Icons.devices_rounded),
                        label: const Text('Find through a computer'),
                      ),
                    FilledButton.icon(
                      onPressed: pair,
                      icon: const Icon(Icons.qr_code_scanner_rounded),
                      label: Text(
                        empty ? 'Scan QR code' : 'Pair another computer',
                      ),
                    ),
                    const SizedBox(height: 14),
                    Text(
                      empty
                          ? 'With Connect, you can pair over mobile data.'
                          : 'Tap a computer to view sessions.',
                      textAlign: TextAlign.center,
                      style: const TextStyle(color: muted, fontSize: 13),
                    ),
                  ],
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _PairIllustration extends StatelessWidget {
  const _PairIllustration();
  @override
  Widget build(BuildContext context) => Center(
    child: ExcludeSemantics(
      child: Container(
        height: 124,
        width: 222,
        decoration: const BoxDecoration(
          gradient: RadialGradient(
            radius: .50,
            colors: [Color(0x486b74f8), bg],
          ),
        ),
        child: Stack(
          alignment: Alignment.center,
          children: [
            Container(
              width: 148,
              height: 94,
              padding: const EdgeInsets.all(10),
              decoration: BoxDecoration(
                borderRadius: BorderRadius.circular(12),
                border: Border.all(width: 2, color: iris),
                color: panel,
              ),
              child: const Icon(Icons.qr_code_2, size: 68, color: iris),
            ),
            Positioned(
              right: 14,
              bottom: 1,
              child: Transform.rotate(
                angle: .1,
                child: Container(
                  width: 50,
                  height: 84,
                  decoration: BoxDecoration(
                    borderRadius: BorderRadius.circular(12),
                    color: bg,
                    border: Border.all(color: iris, width: 2),
                  ),
                  child: const Icon(
                    Icons.check_circle_rounded,
                    color: Color(0xff58c08c),
                    size: 26,
                  ),
                ),
              ),
            ),
          ],
        ),
      ),
    ),
  );
}

class _Step extends StatelessWidget {
  const _Step(this.number, this.text);
  final String number, text;
  @override
  Widget build(BuildContext context) => Row(
    crossAxisAlignment: CrossAxisAlignment.start,
    children: [
      CircleAvatar(
        radius: 13,
        backgroundColor: const Color(0xff24283b),
        foregroundColor: iris,
        child: Text(
          number,
          style: const TextStyle(fontSize: 14, fontWeight: FontWeight.w700),
        ),
      ),
      const SizedBox(width: 12),
      Expanded(
        child: Text(text, style: const TextStyle(fontSize: 15, height: 1.5)),
      ),
    ],
  );
}

class Scan extends StatefulWidget {
  const Scan({super.key, this.invite});
  final Invite? invite;
  @override
  State<Scan> createState() => _ScanState();
}

class _ScanState extends State<Scan> {
  Pairing? pairing;
  String? digits, error;
  @override
  void initState() {
    super.initState();
    if (widget.invite != null) unawaited(scan(null));
  }

  @override
  void dispose() {
    pairing?.close();
    super.dispose();
  }

  Future<void> scan(String? text) async {
    if (pairing != null || error != null || !mounted) return;
    try {
      final connection = Pairing(
        text == null ? widget.invite! : Invite.parse(text),
      );
      setState(() => pairing = connection);
      final computer = await connection.connect(
        (code) {
          if (mounted) {
            HapticFeedback.selectionClick();
            setState(() => digits = code);
          }
        },
        (computer) async {
          final key = 'phone.${computer.fingerprint}';
          final encoded = jsonEncode(computer);
          try {
            await store.write(key: key, value: encoded);
            if (await store.read(key: key) != encoded) {
              throw const PhoneError('Storage failed.');
            }
          } catch (_) {
            throw const PhoneError(
              'Secure storage isn’t available. Unlock your device and try again.',
            );
          }
        },
      );
      if (mounted) Navigator.of(context).pop(computer);
    } catch (e) {
      if (mounted) setState(() => error = describeFailure(e));
    }
  }

  @override
  Widget build(BuildContext context) {
    final code = digits;
    return Scaffold(
      appBar: AppBar(title: const Text('Pair a computer')),
      body: SafeArea(
        child: Center(
          child: SingleChildScrollView(
            padding: const EdgeInsets.all(24),
            child: Column(
              children: [
                if (error != null) ...[
                  const Icon(Icons.link_off_rounded, size: 54, color: iris),
                  const SizedBox(height: 20),
                  Text(error!, textAlign: TextAlign.center),
                  const SizedBox(height: 24),
                  FilledButton(
                    onPressed: () => setState(() {
                      pairing = null;
                      digits = null;
                      error = null;
                    }),
                    child: const Text('Scan again'),
                  ),
                ] else if (pairing == null) ...[
                  const Text(
                    'Scan the code in Access → Pair phone.',
                    textAlign: TextAlign.center,
                    style: TextStyle(
                      fontSize: 20,
                      height: 1.3,
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                  const SizedBox(height: 24),
                  ConstrainedBox(
                    constraints: const BoxConstraints(maxWidth: 380),
                    child: AspectRatio(
                      aspectRatio: 1,
                      child: ClipRRect(
                        borderRadius: BorderRadius.circular(24),
                        child: MobileScanner(
                          onDetect: (capture) {
                            final value =
                                capture.barcodes.firstOrNull?.rawValue;
                            if (value != null) scan(value);
                          },
                          errorBuilder: (context, _) => ColoredBox(
                            color: panel,
                            child: Center(
                              child: Column(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  const Icon(
                                    Icons.no_photography_outlined,
                                    size: 34,
                                  ),
                                  const SizedBox(height: 14),
                                  const Text(
                                    'Allow camera access to scan.',
                                    textAlign: TextAlign.center,
                                  ),
                                  TextButton(
                                    onPressed: openAppSettings,
                                    child: const Text('Open settings'),
                                  ),
                                ],
                              ),
                            ),
                          ),
                        ),
                      ),
                    ),
                  ),
                  const SizedBox(height: 22),
                  const Text(
                    'Only scan a code on your own computer. Pairing gives this phone full control.',
                    textAlign: TextAlign.center,
                    style: TextStyle(color: muted, fontSize: 15, height: 1.5),
                  ),
                ] else if (code == null) ...[
                  const CircularProgressIndicator(),
                  const SizedBox(height: 24),
                  const Text('Connecting to computer…'),
                ] else ...[
                  const Icon(Icons.devices_rounded, color: iris, size: 58),
                  const SizedBox(height: 24),
                  const Text(
                    'Confirm on your computer',
                    textAlign: TextAlign.center,
                    style: TextStyle(fontWeight: FontWeight.bold, fontSize: 26),
                  ),
                  const SizedBox(height: 12),
                  Text(
                    pairing!.invite.ip,
                    style: const TextStyle(color: muted),
                  ),
                  const SizedBox(height: 28),
                  FittedBox(
                    child: Text(
                      '${code.substring(0, 3)} ${code.substring(3)}',
                      style: const TextStyle(
                        fontSize: 46,
                        fontWeight: FontWeight.bold,
                        color: iris,
                        letterSpacing: 5,
                        fontFeatures: [FontFeature.tabularFigures()],
                      ),
                    ),
                  ),
                  const SizedBox(height: 26),
                  const Text(
                    'Enter these six digits and choose Allow full control. Keep this screen open.',
                    textAlign: TextAlign.center,
                    style: TextStyle(color: muted, fontSize: 16, height: 1.5),
                  ),
                ],
              ],
            ),
          ),
        ),
      ),
    );
  }
}
