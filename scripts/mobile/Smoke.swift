import CrabServerKit
import Foundation

let directory = FileManager.default.temporaryDirectory
    .appendingPathComponent("CrabServer тест " + UUID().uuidString)
defer { try? FileManager.default.removeItem(at: directory) }

precondition(CrabServerStart(-1, directory.path) == -1)
precondition(CrabServerStart(0, nil) == -1)
let port = CrabServerStart(0, directory.path)
precondition(port > 0)
precondition(CrabServerIsRunning() && CrabServerPort() == port)
precondition(CrabServerStart(0, directory.path) == -2)
let firewallURL = URL(string: "http://127.0.0.1:\(port)/waf")!
let firewall = try JSONSerialization.jsonObject(with: Data(contentsOf: firewallURL)) as! [String: Any]
let domains = firewall["builtin_domains"] as! [String]
precondition(domains.contains("zorya-tv.pages.dev") && !domains.contains("jac.red"))
precondition((firewall["builtin_traps"] as! [String]).contains("/.env"))
let echo = URL(string: "http://127.0.0.1:\(port)/echo")!
let response = try String(contentsOf: echo, encoding: .utf8)
precondition(response.hasPrefix("CrabServer "))
precondition(CrabServerStop() == 0)
precondition(!CrabServerIsRunning() && CrabServerPort() == 0)
precondition(CrabServerStart(port, directory.path) == port)
precondition(CrabServerStop() == 0)
precondition(CrabServerStartForPlayer(0, directory.path, nil) == -1)
precondition(CrabServerStartForPlayer(0, directory.path, "*") == -1)
let origin = "https://web.vokino.pro"
precondition(CrabServerStartForPlayer(port, directory.path, origin) == port)
var request = URLRequest(url: echo, timeoutInterval: 5)
request.setValue(origin, forHTTPHeaderField: "Origin")
let done = DispatchSemaphore(value: 0)
URLSession.shared.dataTask(with: request) { data, reply, error in
    precondition(error == nil)
    precondition((reply as? HTTPURLResponse)?.statusCode == 200)
    precondition(data == Data(("1.2 " + response).utf8))
    done.signal()
}.resume()
precondition(done.wait(timeout: .now() + 10) == .success)
precondition(CrabServerStop() == 0)
print("Swift /echo", response)
