// BtTray — the macOS menu bar helper for browser-terminal.
//
// A tiny NSStatusItem app with no window and no Dock icon. It speaks
// a JSON-lines protocol with the Node side (src/tray-darwin.js),
// modelled on the wire format systray2 uses:
//
//   stdin  (one JSON object per line, from Node):
//     {"type":"menu","icon":"/abs/path/icon.png","tooltip":"...",
//      "items":[{"id":"open","title":"...","checked":false,
//                "enabled":true} | {"separator":true}, ...]}
//     {"type":"exit"}
//
//   stdout (one JSON object per line, to Node):
//     {"type":"ready"}                 once the status item exists
//     {"type":"clicked","id":"open"}   a menu item was chosen
//
// stdout carries protocol lines only; diagnostics go to stderr.
// If stdin reaches EOF the Node side is gone, so the helper exits
// instead of lingering in the menu bar.
//
// This file is the source of truth for the helper. Release builds
// compile it on CI into a universal (arm64 + x86_64) binary; a plain
// checkout compiles it locally with swiftc (see src/tray-darwin.js).
// Build:  swiftc -O -o BtTray BtTray.swift

import Cocoa

// MARK: - Protocol output

/// Serialized writer for protocol lines on stdout.
final class ProtocolOut {
    static let shared = ProtocolOut()
    private let lock = NSLock()

    func send(_ object: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: []),
              var line = String(data: data, encoding: .utf8) else { return }
        line += "\n"
        lock.lock()
        FileHandle.standardOutput.write(Data(line.utf8))
        lock.unlock()
    }
}

func logError(_ message: String) {
    FileHandle.standardError.write(Data(("BtTray: " + message + "\n").utf8))
}

// MARK: - App delegate

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var statusItem: NSStatusItem!
    private var currentIconPath: String?

    func applicationDidFinishLaunching(_ notification: Notification) {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        if let button = statusItem.button {
            // Fallback until the first menu message supplies an icon.
            button.title = "bt"
            button.toolTip = "browser-terminal"
        }
        statusItem.menu = NSMenu()

        startStdinReader()
        ProtocolOut.shared.send(["type": "ready"])
    }

    // MARK: stdin

    private func startStdinReader() {
        let thread = Thread { [weak self] in
            while let line = readLine(strippingNewline: true) {
                self?.handle(line: line)
            }
            // EOF: the Node process went away; do not linger.
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
        thread.stackSize = 1 << 20
        thread.start()
    }

    private func handle(line: String) {
        guard let data = line.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data, options: []),
              let dict = obj as? [String: Any],
              let type = dict["type"] as? String else {
            logError("ignoring malformed line")
            return
        }
        switch type {
        case "menu":
            DispatchQueue.main.async { [weak self] in self?.rebuildMenu(dict) }
        case "exit":
            DispatchQueue.main.async { NSApp.terminate(nil) }
        default:
            logError("ignoring unknown message type: \(type)")
        }
    }

    // MARK: Menu

    private func rebuildMenu(_ dict: [String: Any]) {
        if let tooltip = dict["tooltip"] as? String {
            statusItem.button?.toolTip = tooltip
        }
        if let iconPath = dict["icon"] as? String, !iconPath.isEmpty, iconPath != currentIconPath {
            currentIconPath = iconPath
            if let image = NSImage(contentsOfFile: iconPath) {
                image.size = NSSize(width: 18, height: 18)
                // Template image: the PNG is a black glyph in the
                // alpha channel only, so the system renders it
                // monochrome and inverts it for light/dark menu
                // bars, like other macOS menu bar icons.
                image.isTemplate = true
                statusItem.button?.image = image
                statusItem.button?.title = ""
            } else {
                logError("could not load icon at \(iconPath)")
            }
        }

        let menu = NSMenu()
        // The Node side decides each item's enabled state (it is
        // how the server state is conveyed: exactly one of Start /
        // Stop is enabled). NSMenu auto-enables items by default,
        // which silently overrides isEnabled for any item whose
        // target responds to the action — with auto-enabling on,
        // both Start and Stop looked selectable regardless of the
        // state we sent. Opt out so the states we set are honoured.
        menu.autoenablesItems = false
        let items = dict["items"] as? [[String: Any]] ?? []
        for entry in items {
            if (entry["separator"] as? Bool) == true {
                menu.addItem(NSMenuItem.separator())
                continue
            }
            let item = NSMenuItem(
                title: entry["title"] as? String ?? "",
                action: #selector(itemClicked(_:)),
                keyEquivalent: ""
            )
            item.target = self
            item.representedObject = entry["id"] as? String
            item.state = ((entry["checked"] as? Bool) == true) ? .on : .off
            item.isEnabled = (entry["enabled"] as? Bool) ?? true
            menu.addItem(item)
        }
        statusItem.menu = menu
    }

    @objc private func itemClicked(_ sender: NSMenuItem) {
        guard let id = sender.representedObject as? String, !id.isEmpty else { return }
        ProtocolOut.shared.send(["type": "clicked", "id": id])
    }
}

// MARK: - Main

let delegate = AppDelegate()
let app = NSApplication.shared
app.delegate = delegate
app.setActivationPolicy(.accessory) // menu bar only, no Dock icon
app.run()
