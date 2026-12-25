import SwiftUI

struct MachineResourcesSheet: View {
    let item: Item
    let onSave: (Int, Int) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var cpus: Int
    @State private var memoryMiB: Int

    init(item: Item, onSave: @escaping (Int, Int) -> Void) {
        self.item = item
        self.onSave = onSave
        _cpus = State(initialValue: item.machine?.cpus ?? 2)
        _memoryMiB = State(initialValue: item.machine?.memoryMiB ?? 2048)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Label("Resources for \(item.name)", systemImage: "memorychip")
                .font(.title2.bold())
            Text("Resource changes are saved to this machine and apply the next time it starts.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)

            Form {
                Stepper("CPUs: \(cpus)", value: $cpus, in: 1...8)
                    .accessibilityLabel("Machine CPU count")
                    .accessibilityValue("\(cpus) CPUs")
                Stepper("Memory: \(memoryMiB) MiB", value: $memoryMiB,
                        in: 1024...8192, step: 512)
                    .accessibilityLabel("Machine memory")
                    .accessibilityValue("\(memoryMiB) mebibytes")
            }
            .formStyle(.grouped)

            HStack {
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Save Resources") { onSave(cpus, memoryMiB) }
                    .keyboardShortcut(.defaultAction)
                    .accessibilityHint("Validates the requested resources against this Mac")
            }
        }
        .padding(20)
        .frame(width: 440, height: 250)
    }
}
