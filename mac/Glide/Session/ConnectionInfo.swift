import AppKit
import SwiftUI

/// Live connection details for one session.
struct ConnectionInfoView: View {
    @ObservedObject var stats: SessionStatsModel
    let pcName: String

    var body: some View {
        // Laid out as Windows App's Connection Information.
        Form {
            Section("Connection") {
                row("Remote PC", pcName)
                row("Transport Protocol", stats.connected ? stats.path.transport : "Not connected")
            }
            Section("Network") {
                row("Round-Trip Time (RTT)", ms(stats.rttMs))
                row("Latency", ms(stats.latencyMs))
                row("Bandwidth", stats.connected ? mbps(stats.kbps) : "–")
            }
            Section {
                row("Resolution", stats.resolution)
                row("Frame Rate", stats.connected ? "\(Int(stats.fps.rounded())) fps" : "–")
                row("Encoder", stats.encoder)
            } header: {
                Text("Display")
            } footer: {
                Text("Details refresh automatically every second.")
                    .font(.system(size: 11)).foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(width: 340)
        .fixedSize(horizontal: false, vertical: true)
    }

    private func row(_ label: String, _ value: String) -> some View {
        LabeledContent(label) {
            Text(value).monospacedDigit().foregroundStyle(.secondary).textSelection(.enabled)
        }
    }

    private func ms(_ v: Double) -> String {
        stats.connected && v > 0 ? "\(Int(v.rounded())) ms" : "–"
    }

    private func mbps(_ kbps: Int) -> String {
        kbps >= 1000 ? String(format: "%.1f Mbps", Double(kbps) / 1000) : "\(kbps) kbps"
    }
}

enum ConnectionInfoPanel {
    private static var panels: [ObjectIdentifier: NSPanel] = [:]

    static func toggle(for c: SessionController) {
        let key = ObjectIdentifier(c)
        if let p = panels[key] {
            if p.isVisible { p.orderOut(nil) } else { p.orderFront(nil) }
            return
        }
        let host = NSHostingController(rootView: ConnectionInfoView(stats: c.stats, pcName: c.pc.displayName))
        let p = NSPanel(contentViewController: host)
        p.styleMask = [.titled, .closable, .utilityWindow]
        p.title = "Connection Information"
        p.isFloatingPanel = true
        p.hidesOnDeactivate = true
        p.isReleasedWhenClosed = false
        if let w = c.window {
            p.setFrameTopLeftPoint(NSPoint(x: w.frame.maxX - p.frame.width - 16, y: w.frame.maxY - 40))
        }
        panels[key] = p
        p.orderFront(nil)
    }

    static func close(for c: SessionController) {
        let key = ObjectIdentifier(c)
        panels[key]?.close()
        panels[key] = nil
    }
}
