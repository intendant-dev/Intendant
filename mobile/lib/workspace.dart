import 'dart:async';
import 'dart:io';

import 'package:file_selector/file_selector.dart';
import 'package:material_ui/material_ui.dart';
import 'package:permission_handler/permission_handler.dart';
import 'package:webview_flutter/webview_flutter.dart';
import 'package:webview_flutter_android/webview_flutter_android.dart';
import 'package:webview_flutter_wkwebview/webview_flutter_wkwebview.dart';

import 'dashboard.dart';
import 'pairing.dart';

class Workspace extends StatefulWidget {
  const Workspace(this.computer, {super.key, this.route, this.title});
  final String? title;
  final String? route;
  final Computer computer;

  @override
  State<Workspace> createState() => _WorkspaceState();
}

class _WorkspaceState extends State<Workspace> {
  Dashboard? session;
  WebViewController? controller;
  String? error;
  bool loading = true;
  late bool focused = widget.route?.isNotEmpty == true;

  Future<void> layout(WebViewController controller) async {
    // Tool pages share the computer's UI. Leave alerts, connection and
    // safety controls visible, and make the dashboard chrome reversible.
    try {
      await controller.runJavaScript('''
        (() => {
          const id = 'phone-tool-layout';
          document.getElementById(id)?.remove();
          if (!${focused ? 'true' : 'false'}) return;
          const style = document.createElement('style');
          style.id = id;
          style.textContent = `
            html.ui-v2 { --ui2-nav-w: 0px !important; }
            html.ui-v2 #ui2-nav:not(#ui2-nav-drawer *) { display: none !important; }
            html.ui-v2:not(:has(#tab-activity.active)) .global-task-bar:not(:focus-within) { display:none !important; }
            html.ui-v2:not(:has(#tab-activity.active)) #app { padding-bottom: env(safe-area-inset-bottom,0px) !important; }
            html.ui-v2 input:not([type=checkbox]):not([type=radio]), html.ui-v2 textarea, html.ui-v2 select { font-size:16px; }
          `;
          document.head.appendChild(style);
          window.dispatchEvent(new Event('resize'));
        })()
      ''');
    } catch (_) {
      if (mounted && this.controller == controller) {
        setState(() => focused = false);
      }
    }
  }

  @override
  void initState() {
    super.initState();
    connect();
  }

  void endSession() {
    session?.close();
    session = null;
    final old = controller;
    controller = null;
    if (old != null) {
      unawaited(old.clearLocalStorage().catchError((_) {}));
    }
  }

  @override
  void dispose() {
    endSession();
    super.dispose();
  }

  Future<String?> dialog(
    String message, {
    bool confirm = false,
    String? initial,
  }) async {
    if (!mounted) return null;
    var value = initial ?? '';
    return showDialog<String>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(
          widget.computer.label,
          maxLines: 2,
          overflow: TextOverflow.ellipsis,
        ),
        scrollable: true,
        content: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Text(message),
            if (initial != null)
              TextFormField(
                initialValue: initial,
                autofocus: true,
                onChanged: (s) => value = s,
              ),
          ],
        ),
        actions: [
          if (confirm || initial != null)
            TextButton(
              onPressed: () => Navigator.pop(context),
              child: const Text('Cancel'),
            ),
          TextButton(
            onPressed: () => Navigator.pop(context, value),
            child: const Text('OK'),
          ),
        ],
      ),
    );
  }

  Future<void> askPermission(WebViewPermissionRequest request) async {
    final needed = <Permission>[];
    for (final type in request.types) {
      if (type == WebViewPermissionResourceType.camera) {
        needed.add(Permission.camera);
      } else if (type == WebViewPermissionResourceType.microphone) {
        needed.add(Permission.microphone);
      } else {
        await request.deny();
        return;
      }
    }
    final names = request.types.map((t) => t.name).join(' and ');
    if (needed.isEmpty ||
        await dialog(
              'Allow the dashboard to use your $names?',
              confirm: true,
            ) ==
            null) {
      await request.deny();
      return;
    }
    if (Platform.isAndroid) {
      for (final permission in needed) {
        if (!await permission.request().isGranted) {
          await request.deny();
          return;
        }
      }
    }
    if (mounted) {
      await request.grant();
    } else {
      await request.deny();
    }
  }

  Future<void> connect() async {
    endSession();
    setState(() {
      error = null;
      loading = true;
    });
    try {
      final bridge = Dashboard(widget.computer);
      session = bridge;
      await bridge.open();
      if (!mounted || session != bridge) return;
      final PlatformWebViewControllerCreationParams params = Platform.isIOS
          ? WebKitWebViewControllerCreationParams(
              allowsInlineMediaPlayback: true,
              mediaTypesRequiringUserAction: const <PlaybackMediaTypes>{},
            )
          : const PlatformWebViewControllerCreationParams();
      final web = WebViewController.fromPlatformCreationParams(
        params,
        onPermissionRequest: askPermission,
      );
      await web.setJavaScriptMode(JavaScriptMode.unrestricted);
      await web.setBackgroundColor(const Color(0xff0b0c10));
      await web.setNavigationDelegate(
        NavigationDelegate(
          onNavigationRequest: (navigation) {
            final url = Uri.tryParse(navigation.url);
            if (url != null &&
                url.scheme == 'http' &&
                url.authority == bridge.origin.authority) {
              return NavigationDecision.navigate;
            }
            return NavigationDecision.prevent;
          },
          onPageFinished: (_) {
            if (mounted && session == bridge) {
              if (focused) unawaited(layout(web));
              setState(() => loading = false);
            }
          },
          onWebResourceError: (failure) {
            if (failure.isForMainFrame == true &&
                mounted &&
                session == bridge) {
              setState(
                () => error = 'Connection interrupted. Your work continues on the computer.',
              );
            }
          },
          onHttpError: (failure) {
            if (failure.request?.uri.removeFragment() == bridge.origin &&
                mounted &&
                session == bridge) {
              setState(
                () =>
                    error = 'Dashboard unavailable. Reconnect to check access.',
              );
            }
          },
        ),
      );
      await web.setOnJavaScriptAlertDialog((r) async {
        await dialog(r.message);
      });
      await web.setOnJavaScriptConfirmDialog(
        (r) async => await dialog(r.message, confirm: true) != null,
      );
      await web.setOnJavaScriptTextInputDialog(
        (r) async =>
            await dialog(r.message, initial: r.defaultText ?? '') ?? '',
      );
      final platform = web.platform;
      if (platform is AndroidWebViewController) {
        await platform.setMediaPlaybackRequiresUserGesture(false);
        await platform.setOnShowFileSelector((params) async {
          if (!mounted || session != bridge) return [];
          if (params.mode == FileSelectorMode.openMultiple) {
            return (await openFiles())
                .map((f) => Uri.file(f.path).toString())
                .toList();
          }
          final file = await openFile();
          return file == null ? [] : [Uri.file(file.path).toString()];
        });
      }
      if (!mounted || session != bridge) return;
      setState(() => controller = web);
      await web.loadRequest(
        bridge.origin.replace(fragment: widget.route),
        headers: bridge.initialHeaders,
      );
    } catch (failure) {
      endSession();
      if (mounted) setState(() => error = describeFailure(failure));
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(
        toolbarHeight: 44,
        leading: IconButton(
          icon: const Icon(Icons.chevron_left),
          tooltip: 'Back',
          onPressed: () => Navigator.pop(context),
        ),
        title: Text(
          focused
              ? (widget.title ?? widget.computer.label)
              : widget.computer.label,
          style: const TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
        ),
        actions: [
          if (widget.route?.isNotEmpty == true)
            IconButton(
              tooltip: focused
                  ? 'Show all dashboard controls'
                  : 'Focus on tool',
              icon: Icon(
                focused
                    ? Icons.space_dashboard_outlined
                    : Icons.fullscreen_rounded,
              ),
              onPressed: loading || controller == null
                  ? null
                  : () {
                      setState(() => focused = !focused);
                      unawaited(layout(controller!));
                    },
            ),
          IconButton(
            tooltip: 'Reconnect',
            icon: const Icon(Icons.refresh_rounded, size: 21),
            onPressed: loading && error == null ? null : connect,
          ),
        ],
      ),
      body: SafeArea(
        top: false,
        child: error != null
            ? Center(
                child: Padding(
                  padding: const EdgeInsets.all(28),
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      const Icon(Icons.cloud_off_outlined, size: 44),
                      const SizedBox(height: 18),
                      Text(
                        error!,
                        textAlign: TextAlign.center,
                        style: const TextStyle(fontSize: 17, height: 1.5),
                      ),
                      const SizedBox(height: 20),
                      FilledButton(
                        onPressed: connect,
                        child: const Text('Reconnect'),
                      ),
                    ],
                  ),
                ),
              )
            : Stack(
                children: [
                  if (controller != null)
                    Positioned.fill(
                      child: WebViewWidget(
                        key: ObjectKey(controller),
                        controller: controller!,
                      ),
                    ),
                  if (loading) const Center(child: CircularProgressIndicator()),
                ],
              ),
      ),
    );
  }
}
