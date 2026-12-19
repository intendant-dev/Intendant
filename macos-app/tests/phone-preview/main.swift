// Compile with BackendSupervisor.swift. No network or installed app required.
import Foundation

// The supervisor also references the app's update bridge, which this test never runs.
func loopbackAdmissionToken(port: Int) -> String? { fatalError("Unexpected update request") }

let files = FileManager.default
let home = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
try files.createDirectory(at: home.appendingPathComponent(".intendant"), withIntermediateDirectories: true)
defer { try? files.removeItem(at: home) }

func defaults(_ environment: [String: String]) -> [String: String] {
    var copy = environment
    BackendSupervisor.applyPhonePreviewDefaults(to: &copy, home: home)
    return copy
}

let preview = defaults(["PATH": "/bin"])
precondition(preview["PATH"] == "/bin")
precondition(preview["INTENDANT_CONNECT_RENDEZVOUS_URL"] == "https://phone.intendant.dev")
precondition(preview["INTENDANT_CONNECT_RELAY_ENDPOINT"] == "phone.intendant.dev:8443")
for key in ["INTENDANT_CONNECT_TOKEN", "INTENDANT_CONNECT_RENDEZVOUS_URL",
            "INTENDANT_CONNECT_RELAY_ENDPOINT", "INTENDANT_HOME"] {
    let custom = [key: "custom"]
    precondition(defaults(custom) == custom)
}
for path in [".intendant/connect.toml", "intendant.toml"] {
    let config = home.appendingPathComponent(path)
    try Data("[connect]\nenabled = false\n".utf8).write(to: config)
    precondition(defaults([:]).isEmpty)
    try files.removeItem(at: config)
}
print("Phone preview settings passed")
