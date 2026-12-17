import SwiftUI

@main
struct GlideApp: App {
    var body: some Scene {
        WindowGroup {
            HomeView()
                .onAppear { TestHooks.launched() }
        }
    }
}
