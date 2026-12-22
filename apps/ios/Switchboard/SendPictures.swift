import PhotosUI
import SwiftUI
import SwitchboardKit

/// A picture about to be sent: made smaller, and as a new JPEG, so where and when it was taken
/// stay on the phone.
struct OutgoingPicture: Identifiable, Equatable {
    static let most = 4
    /// The hub takes up to 700 KB.
    private static let maxBytes = 690 * 1024
    let id = UUID()
    let data: Data
    let thumb: UIImage

    static func == (a: Self, b: Self) -> Bool { a.id == b.id }

    static func prepare(_ original: Data) async -> OutgoingPicture? {
        await Task.detached(priority: .userInitiated) {
            guard let image = UIImage(data: original), image.size.width > 0, image.size.height > 0 else { return nil }
            var side: CGFloat = 2000
            while side >= 500 {
                let scale = min(1, side / max(image.size.width * image.scale, image.size.height * image.scale))
                let size = CGSize(width: (image.size.width * image.scale * scale).rounded(), height: (image.size.height * image.scale * scale).rounded())
                let format = UIGraphicsImageRendererFormat()
                format.scale = 1
                format.opaque = true
                let small = UIGraphicsImageRenderer(size: size, format: format).image { ctx in
                    UIColor.white.setFill()
                    ctx.fill(CGRect(origin: .zero, size: size))
                    image.draw(in: CGRect(origin: .zero, size: size))
                }
                for quality in [0.85, 0.7, 0.5] {
                    if let data = small.jpegData(compressionQuality: quality), data.count <= maxBytes {
                        let h: CGFloat = 216
                        let thumb = small.preparingThumbnail(of: CGSize(width: h * size.width / size.height, height: h)) ?? small
                        return OutgoingPicture(data: data, thumb: thumb)
                    }
                }
                side *= 0.75
            }
            return nil
        }.value
    }
}

/// The pictures going with a message, each with a way to take it off again.
struct OutgoingRow: View {
    @Environment(Voice.self) private var voice

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 10) {
                ForEach(Array(voice.pictures.enumerated()), id: \.element.id) { i, p in
                    Image(uiImage: p.thumb).resizable().scaledToFill()
                        .frame(width: 72 * min(max(p.thumb.size.width / p.thumb.size.height, 0.5), 2), height: 72)
                        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(Ink.line))
                        .accessibilityLabel("Image \(i + 1)")
                        .accessibilityIdentifier("outgoing-\(i)")
                        .overlay(alignment: .topTrailing) {
                            Button { voice.pictures.removeAll { $0.id == p.id } } label: {
                                Image(systemName: "xmark.circle.fill")
                                    .symbolRenderingMode(.palette).foregroundStyle(.white, .black.opacity(0.65))
                                    .font(.system(size: 20))
                                    .frame(width: 44, height: 44, alignment: .topTrailing)
                                    .padding(4)
                                    .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Remove image \(i + 1)")
                        }
                }
            }
        }
    }
}

/// Opens the photo library. It runs apart from the app, which sees only what's picked.
struct AddPictures: ViewModifier {
    @Environment(Voice.self) private var voice
    @Binding var shown: Bool
    let failed: (String) -> Void
    @State private var picked: [PhotosPickerItem] = []

    func body(content: Content) -> some View {
        content
            .photosPicker(isPresented: $shown, selection: $picked,
                          maxSelectionCount: max(1, OutgoingPicture.most - voice.pictures.count), matching: .images)
            .onChange(of: picked) { _, items in
                guard !items.isEmpty else { return }
                picked = []
                Task {
                    for item in items where voice.pictures.count < OutgoingPicture.most {
                        guard let data = try? await item.loadTransferable(type: Data.self), let p = await OutgoingPicture.prepare(data) else {
                            failed("One of those images couldn't be read.")
                            continue
                        }
                        if voice.phase == .review { voice.pictures.append(p) }
                    }
                }
            }
    }
}
