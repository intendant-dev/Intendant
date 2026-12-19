# Intendant on iPhone and Android

Run the matching computer build with its normal direct mTLS dashboard. On the computer, open **Access → Pair phone**. When Connect is available, leave **Use Connect** selected to pair over any internet connection. Scan the QR in the Intendant app. Type the six digits shown on the phone into the computer and choose **Allow full control**.

Each phone gets a separate owner identity. Only pair devices you control. Revoke a lost device under **Access → People & Devices** on the computer. Forgetting a computer in the phone app deletes the local credential. It leaves the computer's grant intact.

## What runs where

The phone connects independently to each saved computer. The app renders the computer list, session list, transcript, task composer, steering and action approvals. On a computer’s session list, tap the settings icon to open **Settings → Agent accounts**. The computer runs agents and owns the access policy. **Full dashboard** opens that specific computer’s dashboard for displays, files, terminals, questions, advanced settings and administration. No dashboard is loaded at startup or when reading sessions.

With Connect registered, the QR code carries the routing address and a pin for the computer’s access certificate. Pairing runs through the relay without opening a temporary inbound port on the host. Only the computer can complete the six-digit approval. Switch off **Use Connect** for local pairing. A local-only code requires direct connectivity and opens a temporary port for up to two minutes. Older direct-only phones can pair again to opt in.

The phone tries direct access first. If the direct network is unreachable, an opted-in phone can use Connect’s TLS passthrough. **Via Connect** indicates this route. Both routes require the same pinned computer certificate and individual client identity. Remote activation depends on a reachable relay. Use a stable private VPN address if you have no relay. Keep the host awake. Re-pair after changing the access certificate or the relay address. Live updates run in the foreground and reconnect on return. There is no background push service.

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
