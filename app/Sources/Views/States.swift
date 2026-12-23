import SwiftUI
import AppKit
struct LoadingView: View {
    let resource: Resource
    let reduceMotion: Bool

    var body: some View {
        if reduceMotion {
            Text("Loading \(resource.rawValue)…")
                .foregroundStyle(.secondary)
                .accessibilityLabel("Loading \(resource.rawValue)")
        } else {
            ProgressView()
                .accessibilityLabel("Loading \(resource.rawValue)")
        }
    }
}

struct EmptyStateView: View {
    let resource: Resource
    let query: String
    let busy: Bool
    let onNew: () -> Void
    let onClear: () -> Void

    var body: some View {
        ContentUnavailableView {
            Label(query.isEmpty ? "No " + resource.rawValue : "No matches",
                  systemImage: resource.symbol)
        } description: {
            Text(query.isEmpty ? "Create one to get started." : "Try a different filter.")
        } actions: {
            if query.isEmpty {
                Button("New…") { onNew() }.disabled(busy)
            } else {
                Button("Clear Search") { onClear() }
            }
        }
    }
}

struct RuntimeErrorView: View {
    let runtime: Runtime
    let error: String
    let busy: Bool
    let reduceTransparency: Bool
    let onRetry: () -> Void
    let onStart: () -> Void

    private var material: AnyShapeStyle {
        reduceTransparency
            ? AnyShapeStyle(Color(nsColor: .windowBackgroundColor))
            : AnyShapeStyle(.regularMaterial)
    }

    var body: some View {
        VStack(spacing: 16) {
            Image(systemName: "shippingbox").font(.system(size: 42)).foregroundStyle(.orange)
                .accessibilityHidden(true)
            Text(runtime.title).font(.title.bold())
            Text(runtime == .apple ? "Use Apple’s container CLI to run Linux containers on this Mac." :
                 "First start downloads Ubuntu and installs Docker in a private VM. Requires Homebrew QEMU.")
                .multilineTextAlignment(.center).frame(width: 385)
            HStack(spacing: 10) {
                Button("Retry") { onRetry() }.buttonStyle(.bordered)
                StartRuntimeButton(onStart: onStart)
            }
            .padding(8)
            .background(material, in: Capsule())
            DisclosureGroup("Connection details") {
                Text(error).font(.caption.monospaced()).textSelection(.enabled)
            }.frame(width: 380)
        }.padding(28)
            .background(material, in: RoundedRectangle(cornerRadius: 20))
            .disabled(busy)
    }
}

struct StartRuntimeButton: View {
    let onStart: () -> Void

    var body: some View {
        if #available(macOS 26, *) {
            Button("Start runtime") { onStart() }.buttonStyle(.glassProminent)
        } else {
            Button("Start runtime") { onStart() }.buttonStyle(.borderedProminent)
        }
    }
}

// MARK: - Table

struct StatusIndicator: View {
    let running: Bool
    let state: String
    let useSymbol: Bool

    var body: some View {
        if useSymbol {
            Image(systemName: running ? "play.circle.fill" : "stop.circle")
                .foregroundStyle(running ? Color.green : Color.secondary)
                .accessibilityHidden(true)
        } else {
            Circle()
                .fill(running ? Color.green : Color.gray)
                .frame(width: 7, height: 7)
                .help(state)
                .accessibilityHidden(true)
        }
    }
}

