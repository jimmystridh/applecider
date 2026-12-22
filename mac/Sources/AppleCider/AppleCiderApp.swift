import IPCKit
import SwiftUI

@main
struct AppleCiderApp: App {
    @StateObject private var model = AppModel()

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(model)
                .environmentObject(model.live)
                .task { await model.connect() }
        }

        MenuBarExtra("Apple Cider", systemImage: "archivebox") {
            MenuBarView()
                .environmentObject(model)
        }
    }
}

struct MenuBarView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        if model.connected {
            Text("Saved \(formatBytes(model.totalSavedBytes)) by compression")
            let running = model.jobs.filter { $0.state == .running || $0.state == .paused }
            if running.isEmpty {
                Text("Idle")
            } else {
                Text("\(running.count) job(s) active")
            }
            Divider()
            ForEach(model.roots) { root in
                Button("Sweep \(root.name) Now") {
                    Task { await model.compress(rootId: root.id) }
                }
            }
        } else {
            Text("Agent not connected")
        }
        Divider()
        Button("Quit Apple Cider") {
            NSApplication.shared.terminate(nil)
        }
    }
}
