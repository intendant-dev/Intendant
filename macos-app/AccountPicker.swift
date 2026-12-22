import Cocoa
import LocalAuthentication
import WebKit

/// The page selects named accounts. Only a fresh device-owner authorization
/// can start a transfer. The app talks exclusively to its own pinned daemon.
/// It gives the page availability flags and result codes, never file contents.
@MainActor
final class AccountPicker: NSObject, WKScriptMessageHandlerWithReply {
    weak var app: AppDelegate?
    private var pending = false
    private let noRedirect = NoRedirect()

    private let home: URL
    init(app: AppDelegate, home: URL) {
        self.app = app
        self.home = home
    }

    private final class NoRedirect: NSObject, URLSessionTaskDelegate {
        func urlSession(_ session: URLSession, task: URLSessionTask,
                        willPerformHTTPRedirection response: HTTPURLResponse,
                        newRequest request: URLRequest,
                        completionHandler: @escaping (URLRequest?) -> Void) {
            completionHandler(nil)
        }
    }

    struct Destination: Codable, Equatable {
        let peer_id: String
        let label: String
        let origin: String
        let pin: String
    }
    struct Listing: Decodable { let account_destinations: [Destination] }
    struct Choice: Decodable {
        let destination: Destination
        let accounts: [Account]
    }

    enum Account: String, Codable, CaseIterable {
        case codex, claude, kimi, pi, agy

        var name: String {
            switch self {
            case .codex: return "Codex"
            case .claude: return "Claude Code"
            case .kimi: return "Kimi Code"
            case .pi: return "Pi (OpenRouter API key)"
            case .agy: return "Antigravity"
            }
        }

        // Only standard user-owned, regular files are eligible. Never
        // follow links, run a provider command, or consult the Keychain.
        func regularFile(in home: URL) -> URL? {
            let components: [String]
            switch self {
            case .codex: components = [".codex", "auth.json"]
            case .claude: components = [".claude", ".credentials.json"]
            case .kimi: components = [".kimi-code", "credentials", "kimi-code.json"]
            case .pi: components = [".pi", "agent", "auth.json"]
            case .agy: components = [".gemini", "antigravity-cli", "antigravity-oauth-token"]
            }
            var url = home
            for (index, part) in components.enumerated() {
                url.appendPathComponent(part)
                let last = index == components.count - 1
                guard let a = try? FileManager.default.attributesOfItem(atPath: url.path),
                      a[.type] as? FileAttributeType == (last ? .typeRegular : .typeDirectory),
                      (a[.ownerAccountID] as? NSNumber)?.uint32Value == getuid(),
                      let mode = a[.posixPermissions] as? NSNumber, mode.intValue & 0o022 == 0
                else { return nil }
                if last, !(1...maxBytes).contains((a[.size] as? NSNumber)?.intValue ?? 0) { return nil }
            }
            return url
        }

        var maxBytes: Int { self == .agy ? 16384 : 131072 }

        // Only after device-owner authorization. The CLI owns the format
        // of its one-purpose file. Preserve its bytes and let the receiving
        // CLI verify the copy. This value never enters the WebKit reply.
        func selectedLogin(_ data: Data) -> [String:Any]? {
            guard !data.isEmpty, data.count <= maxBytes else { return nil }
            if self == .agy { return ["profile": data.base64EncodedString()] }
            guard let object = try? JSONSerialization.jsonObject(with: data) as? [String:Any] else { return nil }
            return projection(object)
        }

        // Discard unrelated providers, custom commands and MCP secrets
        // before even the loopback hop. Rust validates the projection again.
        func projection(_ raw: [String:Any]) -> [String:Any]? {
            switch self {
            case .agy: return nil
            case .pi:
                guard let entry = raw["openrouter"] as? [String:Any],
                      entry["type"] as? String == "api_key",
                      let key = entry["key"] as? String,
                      key.range(of: #"^sk-or-[A-Za-z0-9_-]+$"#, options: .regularExpression) != nil
                else { return nil }
                return ["openrouter":["type":"api_key", "key":key]]
            case .codex:
                guard raw["OPENAI_API_KEY"] == nil || raw["OPENAI_API_KEY"] is NSNull,
                      raw["auth_mode"] == nil || raw["auth_mode"] as? String == "chatgpt",
                      let tokens = raw["tokens"] as? [String:Any] else { return nil }
                var login: [String:Any] = ["tokens": tokens.filter {
                    ["access_token","refresh_token","account_id","id_token"].contains($0.key)
                }]
                login["last_refresh"] = raw["last_refresh"] as? String
                return login
            case .claude:
                guard let value = raw["claudeAiOauth"] as? [String:Any] else { return nil }
                return ["claudeAiOauth": value.filter {
                    ["accessToken","refreshToken","expiresAt","subscriptionType","rateLimitTier","scopes"].contains($0.key)
                }]
            case .kimi:
                return raw.filter { ["access_token","refresh_token","expires_at","expires_in","token_type","scope"].contains($0.key) }
            }
        }
    }

    private static func dashboard(_ url: URL?) -> Bool {
        guard let url else { return false }
        return url.scheme == "intendant" && url.host == "backend" && url.port == nil &&
            url.user == nil && url.password == nil && ["/", "/app"].contains(url.path)
    }

    func userContentController(_ userContentController: WKUserContentController,
                               didReceive message: WKScriptMessage,
                               replyHandler: @escaping (Any?, String?) -> Void) {
        guard let app, message.webView === app.webView, message.frameInfo.isMainFrame,
              Self.dashboard(message.frameInfo.request.url), Self.dashboard(app.webView.url),
              app.backendTrustDelegate?.pinnedServerCertDER != nil,
              app.launchPlan.usesTLS, let body = message.body as? [String:Any]
        else { replyHandler(nil, "Use the dashboard in the Intendant app."); return }

        if body["action"] as? String == "available" {
            replyHandler(Account.allCases.filter { $0.regularFile(in: home) != nil }.map(\.rawValue), nil)
            return
        }
        guard !pending, NSApp.isActive, app.window.isKeyWindow,
              body["action"] as? String == "copy",
              let data = try? JSONSerialization.data(withJSONObject: body),
              let choice = try? JSONDecoder().decode(Choice.self, from: data),
              !choice.accounts.isEmpty, choice.accounts.count <= Account.allCases.count,
              Set(choice.accounts).count == choice.accounts.count,
              let token = loopbackAdmissionToken(port: app.port), !token.isEmpty
        else { replyHandler(nil, "Choose the accounts in the active Intendant window."); return }

        let port = app.port
        let origin = "https://127.0.0.1:\(port)"
        let view = app.webView
        let session = app.backendSession!
        let target = choice.destination
        pending = true
        Task { @MainActor in
            defer { pending = false }
            @MainActor func current() -> Bool {
                app.port == port && app.webView === view && Self.dashboard(app.webView.url)
            }
            @MainActor func loopback(_ path: String, body: Data? = nil) async throws -> (Data, Int) {
                guard current(), let url = URL(string: origin + path) else { throw URLError(.cancelled) }
                var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 36)
                request.setValue(token, forHTTPHeaderField: "x-intendant-loopback-token")
                request.setValue(origin, forHTTPHeaderField: "Origin")
                if let body {
                    request.httpMethod = "POST"
                    request.setValue("application/json", forHTTPHeaderField: "Content-Type")
                    request.httpBody = body
                }
                let (data, response) = try await session.data(for: request, delegate: noRedirect)
                return (data, (response as? HTTPURLResponse)?.statusCode ?? 0)
            }
            guard let (bytes, status) = try? await loopback("/api/peers"), status == 200,
                  let list = try? JSONDecoder().decode(Listing.self, from: bytes),
                  list.account_destinations.contains(target), current(),
                  !target.label.isEmpty, target.label.count <= 80,
                  !target.label.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }),
                  NSApp.isActive, app.window.isKeyWindow
            else { replyHandler(nil, "The computer changed. Reconnect and choose it again."); return }

            let names = choice.accounts.map(\.name).joined(separator: ", ")
            let reason = "Copy \(names) to \(target.label) (\(target.origin), certificate \(target.pin.prefix(12))). The destination keeps access after you disconnect."
            let context = LAContext()
            context.touchIDAuthenticationAllowableReuseDuration = 0
            defer { context.invalidate() }
            guard (try? await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason)) == true,
                  current() else { replyHandler(["cancelled":true], nil); return }

            var results = [String:String]()
            for account in choice.accounts {
                let id = account.rawValue
                guard current(), let url = account.regularFile(in: home),
                      let file = try? FileHandle(forReadingFrom: url)
                else { results[id] = "unavailable"; continue }
                defer { try? file.close() }
                guard let bytes = try? file.read(upToCount: account.maxBytes + 1),
                      let login = account.selectedLogin(bytes),
                      let body = try? JSONSerialization.data(withJSONObject: [
                        "destination": ["peer_id":target.peer_id, "origin":target.origin, "label":target.label, "pin":target.pin],
                        "selection": ["provider":id, "login":login] as [String:Any]
                      ] as [String:Any])
                else { results[id] = "unsupported"; continue }
                do {
                    let (data, code) = try await loopback("/api/agent-accounts/import", body: body)
                    let response = try? JSONSerialization.jsonObject(with: data) as? [String:Any]
                    if code == 200 && response?["saved"] as? Bool == true {
                        results[id] = account == .agy ? (response?["verified"] as? Bool == true ? "verified" : "unconfirmed") : "saved"
                    }
                    else if code == 422 && account == .agy { results[id] = "not_portable" }
                    else if code == 409 && (response?["error"] as? String)?.hasPrefix("Skipped.") == true { results[id] = "exists" }
                    else { results[id] = code == 400 ? "unsupported" : "refused" }
                } catch { results[id] = "unconfirmed" }
            }
            replyHandler(["results":results], nil)
        }
    }
}
