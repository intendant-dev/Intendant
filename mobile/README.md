# Intendant on iPhone and Android

Open **Access** in Intendant on your computer. Under **Phone app**, turn on Connect to use mobile data or Wi-Fi. Choose **Pair phone** and leave **Use Connect** checked. Scan the QR in the Intendant app. Type the six digits shown on the phone into the computer and choose **Allow full control**.

Each phone gets a separate owner identity. Only pair devices you control. Revoke a lost device under **Access → People & Devices** on the computer. Forgetting a computer in the phone app deletes the local credential. It leaves the computer's grant intact.

### Pair through another computer

If you already control a Mac that connects directly to a second computer,
open **Access → Pair phone → Pair through another computer** on the second
computer. Choose the Mac and share the invitation. On your phone, tap
**Computers → Find through a computer**, choose the Mac, then select the
second computer. Confirm the six digits there. Any paired computer with a
direct pinned connection can serve as the helper. The invitation works once
and expires after two minutes. Each computer can revoke the phone separately.

## What runs where

With one paired computer, the app opens its Home screen automatically. Tap the computer icon to switch or manage machines. The computer runs agents and checks permissions. The phone manages its own navigation, session state and connection to each computer.

- **Home** shows live tasks, approvals, questions and recent projects. Start a new task with an agent, a model and a project folder.
- **Sessions** filters live and past work. Open a conversation to read output, respond to requests, steer a task or resume it.
- **Agenda** shows open and blocked tasks. Add work or mark a task complete.
- **Tools** includes file browsing and text editing, memory search, usage, plugins and worktrees. A save checks the file version first and refuses to overwrite newer edits.
- **Settings → Agent accounts** manages Codex, Claude Code, Kimi Code and Antigravity. For Pi, open Terminal and run `pi`, then `/login`. Antigravity uses the computer’s `agy login --status` and `agy login --no-browser`. Complete Google sign-in in your system browser.

Terminal, live displays, Station, advanced settings and administration use the paired computer’s dashboard on demand. Use the toolbar to restore all dashboard controls from a focused tool. The dashboard stays unloaded during native navigation and session reading.

With Connect registered, the QR code carries the routing address and a pin for the computer’s access certificate. Pairing runs through the relay without opening a temporary inbound port on the host. Only the computer can complete the six-digit approval. Switch off **Use Connect** for local pairing. A local-only code requires direct connectivity and opens a temporary port for up to two minutes. Older direct-only phones can pair again to opt in.

The phone tries direct access first. If the direct network is unreachable, an opted-in phone can use Connect’s TLS passthrough. **Via Connect** indicates this route. Both routes require the same pinned computer certificate and individual client identity. The built-in phone relay at `phone.intendant.dev` needs no account. The computer and the phone need outbound access to HTTPS and TCP port 8443. Keep the host awake. Re-pair after changing the access certificate or the relay address. Live updates run in the foreground and reconnect on return. There is no background push service.

## Build

Use Flutter 3.50.3, Java 17 and the Android SDK for Android, or Xcode on macOS for iOS. Run these from `mobile/`.

```sh
flutter pub get --enforce-lockfile
flutter analyze
flutter test
flutter build apk --debug
flutter build ios --simulator --debug
flutter build ios --release --no-codesign
```

The debug APK is a test build. An unsigned device build cannot be installed on an iPhone. For a device, configure the signing team and a registered bundle ID in `ios/Runner.xcworkspace` and build for that device. No distribution credentials are checked in.

## Transport

The QR pins the access server leaf and carries a one-use random secret. The phone verifies the pin before sending the secret, receives a random confirmation code and shows it to the owner. A matching owner confirmation allows a new PKCS#12 client identity to be delivered over that same TLS connection. The host grants root only after an acknowledgement of secure storage. The original desktop credential stays on the computer. The app uses device-local iOS Keychain storage or encrypted Android storage.

Native traffic goes directly to pinned HTTPS and WSS. The optional dashboard uses a private, ephemeral IPv4 loopback server because platform WebViews differ in how they handle client certificates for WebSockets. The app supplies a one-use request header for bootstrap. A per-opening HttpOnly session cookie, host and origin checks gate requests. The bridge targets one pinned computer and closes when the view closes. The app trusts the paired daemon, including the UI it serves. Only connect to a computer you control.
