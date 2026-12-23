import SwiftUI
struct GlassBar: ViewModifier {
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    func body(content: Content) -> some View {
        if #available(macOS 26, *), !reduceTransparency {
            content
                .padding(12)
                .glassEffect(.regular, in: .rect(cornerRadius: 14))
                .padding([.horizontal, .bottom], 12)
        } else {
            content.padding(16)
        }
    }
}

struct GlassFooter: ViewModifier {
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    func body(content: Content) -> some View {
        if #available(macOS 26, *), !reduceTransparency {
            content
                .padding(12)
                .glassEffect(.regular, in: .rect(cornerRadius: 14))
                .padding([.horizontal, .bottom], 10)
        } else {
            content.padding()
        }
    }
}

