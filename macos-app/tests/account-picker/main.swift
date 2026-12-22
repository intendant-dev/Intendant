import Cocoa
import WebKit

// No daemon, real homes, admission tokens or device authorization in this test.
final class AppDelegate {
    struct Launch { let usesTLS = true }
    struct Trust { let pinnedServerCertDER = Data([1]) }
    let launchPlan = Launch()
    let backendTrustDelegate: Trust? = Trust()
    var webView: WKWebView!
    var window: NSWindow!
    let port = 0
    var backendSession: URLSession!
}
func loopbackAdmissionToken(port: Int) -> String? { fatalError("unexpected transfer attempt") }

final class Page: NSObject, WKURLSchemeHandler, WKScriptMessageHandler {
    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        let html = """
        <script>
        const bridge=window.webkit.messageHandlers;
        bridge.accountPicker.postMessage({action:'available'}).then(
          rows=>bridge.result.postMessage(rows),
          error=>bridge.result.postMessage(String(error)));
        </script>
        """
        let data = Data(html.utf8)
        task.didReceive(URLResponse(url: task.request.url!, mimeType:"text/html",
                                   expectedContentLength:data.count, textEncodingName:"utf-8"))
        task.didReceive(data)
        task.didFinish()
    }
    func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {}
    var result: Any?
    func userContentController(_ userContentController: WKUserContentController,
                               didReceive message: WKScriptMessage) {
        result = message.body
    }
}

@MainActor
func test() throws {
    let fm = FileManager.default
    let root = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
    try fm.createDirectory(at: root, withIntermediateDirectories: false)
    defer { try? fm.removeItem(at: root) }
    let dir = root.appendingPathComponent(".pi/agent", isDirectory: true)
    try fm.createDirectory(at: dir, withIntermediateDirectories: true)
    let fixture = dir.appendingPathComponent("auth.json")
    // An invalid body should not be parsed by the availability check.
    try Data("fixture".utf8).write(to: fixture)
    try fm.createSymbolicLink(at:root.appendingPathComponent(".codex"),withDestinationURL:dir)
    let agyDir = root.appendingPathComponent(".gemini/antigravity-cli", isDirectory:true)
    try fm.createDirectory(at:agyDir,withIntermediateDirectories:true)
    let agyFile=agyDir.appendingPathComponent("antigravity-oauth-token")
    let opaque=Data([0x80,0x01,0x00,0xff,0x0a])
    try opaque.write(to:agyFile)
    typealias Agent = AccountPicker.Account
    precondition(Agent.agy.regularFile(in:root)==agyFile)
    precondition(Agent.agy.selectedLogin(opaque)?["profile"] as? String == opaque.base64EncodedString())
    precondition(Agent.agy.selectedLogin(Data()) == nil)
    precondition(Agent.agy.selectedLogin(Data(repeating:1,count:16385)) == nil)
    precondition(Agent.codex.selectedLogin(opaque) == nil)
    precondition(Agent.codex.regularFile(in: root) == nil)
    precondition(Agent.pi.regularFile(in: root) != nil)
    let item: [String: Any] = ["openrouter": ["type":"api_key","key":"sk-or-fixture","other":"omit"],
                               "extra": ["type":"api_key","key":"omit"]]
    let selected = Agent.pi.projection(item)!
    let encoded = try JSONSerialization.data(withJSONObject: selected)
    precondition(!String(decoding: encoded,as:UTF8.self).contains("omit"))
    precondition(Agent.pi.projection(["openrouter":["type":"api_key","key":"!false"]]) == nil)
    precondition(Agent.codex.projection(["OPENAI_API_KEY":"fixture","tokens":["account_id":"x"]]) == nil)
    let app = AppDelegate()
    let page = Page()
    let config = WKWebViewConfiguration()
    config.websiteDataStore = .nonPersistent()
    config.setURLSchemeHandler(page, forURLScheme:"intendant")
    config.userContentController.addScriptMessageHandler(
        AccountPicker(app:app,home:root),contentWorld:.page,name:"accountPicker")
    config.userContentController.add(page,name:"result")
    app.webView = WKWebView(frame:.zero,configuration:config)
    for host in ["backend","untrusted"] {
        page.result = nil
        app.webView.load(URLRequest(url: URL(string:"intendant://\(host)/#settings/accounts")!))
        let end = Date().addingTimeInterval(25)
        while page.result == nil && end.timeIntervalSinceNow > 0 {
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        }
        if host == "backend" {
            precondition(page.result as? [String] == ["pi","agy"],"expected only the two synthetic accounts")
        } else {
            precondition(page.result is String, "foreign origins must be refused")
        }
    }
    print("Account selection, projection, symlink refusal and real WebKit origin checks passed.")
}
_ = NSApplication.shared
NSApp.setActivationPolicy(.prohibited)
try MainActor.assumeIsolated { try test() }
