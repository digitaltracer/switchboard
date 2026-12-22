import SwiftUI
import SwitchboardKit

/// Pictures from agents' conversations. They can't be masked, so they show only once turned on,
/// and they are kept in memory only.
@MainActor
@Observable
final class Pictures {
    /// Nil until the hub has said, and with a hub that has none to give.
    private(set) var on: Bool?
    @ObservationIgnored private let files = NSCache<NSString, NSData>()
    @ObservationIgnored private let thumbs = NSCache<NSString, UIImage>()
    @ObservationIgnored private var loading: [String: Task<Data, Error>] = [:]
    @ObservationIgnored private var free = 3
    @ObservationIgnored private var queue: [CheckedContinuation<Void, Never>] = []

    init() {
        files.totalCostLimit = 40 << 20
        thumbs.countLimit = 200
    }

    func load(_ hub: Hub?) async {
        if let hub, let now = try? await hub.imagesOn() { on = now }
    }

    func set(_ now: Bool, _ hub: Hub?) async throws {
        guard let hub else { return }
        try await hub.setImagesOn(now)
        on = now
        if !now { forget() }
    }

    func forget() {
        files.removeAllObjects()
        thumbs.removeAllObjects()
    }

    func reset() {
        forget()
        on = nil
    }

    private static func key(_ source: ConversationSource, _ ref: Schemas.ImageRef) -> String { "\(source)#\(ref.id)" }

    /// Three at a time, so a long conversation doesn't crowd out everything else.
    private func file(_ hub: Hub, _ source: ConversationSource, _ ref: Schemas.ImageRef) async throws -> Data {
        let key = Self.key(source, ref)
        if let d = files.object(forKey: key as NSString) { return d as Data }
        if let task = loading[key] { return try await task.value }
        let task = Task {
            if free > 0 { free -= 1 } else { await withCheckedContinuation { queue.append($0) } }
            defer { if queue.isEmpty { free += 1 } else { queue.removeFirst().resume() } }
            return try await hub.image(source, id: ref.id)
        }
        loading[key] = task
        defer { loading[key] = nil }
        do {
            let d = try await task.value
            files.setObject(d as NSData, forKey: key as NSString, cost: d.count)
            return d
        } catch let e as HubError where e.code == "images_off" {
            on = false
            throw e
        }
    }

    func full(_ hub: Hub, _ source: ConversationSource, _ ref: Schemas.ImageRef) async throws -> UIImage {
        guard let image = UIImage(data: try await file(hub, source, ref)) else { throw HubError.unexpected("this picture can't be shown") }
        return await image.byPreparingForDisplay() ?? image
    }

    func thumb(_ hub: Hub, _ source: ConversationSource, _ ref: Schemas.ImageRef) async throws -> UIImage {
        let key = Self.key(source, ref) as NSString
        if let t = thumbs.object(forKey: key) { return t }
        guard let image = UIImage(data: try await file(hub, source, ref)), image.size.height > 0 else {
            throw HubError.unexpected("this picture can't be shown")
        }
        let h = PictureStrip.height * 3
        let small = await image.byPreparingThumbnail(ofSize: CGSize(width: h * image.size.width / image.size.height, height: h)) ?? image
        thumbs.setObject(small, forKey: key)
        return small
    }
}

extension EnvironmentValues {
    /// Whose conversation the rows below belong to.
    @Entry var pictureSource: ConversationSource?
}

/// Thumbnails in a row, loaded once they scroll into view; or, while pictures are off, how many
/// there are and a way to turn them on.
struct PictureStrip: View {
    static let height: CGFloat = 96
    @Environment(AppModel.self) private var model
    @Environment(\.pictureSource) private var source
    let images: [Schemas.ImageRef]
    /// The owner's own, on the right under their message.
    var mine = false
    @State private var seen = false
    @State private var asking = false
    @State private var error: String?
    @State private var open: Open?

    private struct Open: Identifiable { let id: Int }

    var body: some View {
        if let source, !images.isEmpty, let on = model.pictures.on {
            if on {
                ScrollView(.horizontal, showsIndicators: false) {
                    LazyHStack(spacing: 8) {
                        ForEach(Array(images.enumerated()), id: \.element.id) { i, ref in
                            PictureTile(source: source, ref: ref, load: seen) { open = Open(id: i) }
                                .accessibilityLabel("Image \(i + 1) of \(images.count)")
                        }
                    }
                }
                .frame(height: Self.height)
                .modifier(Trailing(on: mine))
                .modifier(Seen(seen: $seen))
                .accessibilityIdentifier("pictures")
                .fullScreenCover(item: $open) { PictureViewer(source: source, images: images, at: $0.id) }
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    Button { asking = true } label: {
                        Label("\(images.count) \(images.count == 1 ? "image" : "images") · Show", systemImage: "photo")
                            .font(Face.geist(13, .medium, relativeTo: .footnote))
                            .foregroundStyle(Ink.ac)
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("showPictures")
                    if let error { Note(text: error, color: Ink.bad) }
                }
                .sheet(isPresented: $asking) {
                    ChoiceSheet(title: "Show images from agents?", choices: [
                        .init(title: "Show images", detail: PictureSettingsSection.why, destructive: false) {
                            Task {
                                do { try await model.pictures.set(true, model.hub) } catch { self.error = error.localizedDescription }
                            }
                        },
                    ])
                }
            }
        }
    }
}

/// Content narrower than the row sits at its end.
private struct Trailing: ViewModifier {
    let on: Bool

    func body(content: Content) -> some View {
        if on { content.defaultScrollAnchor(.trailing).fixedSize(horizontal: false, vertical: true) } else { content }
    }
}

/// Turns true once the view has been on screen. Before iOS 18 nothing says so; it's true at once.
private struct Seen: ViewModifier {
    @Binding var seen: Bool

    func body(content: Content) -> some View {
        if #available(iOS 18.0, *) {
            content.onScrollVisibilityChange(threshold: 0.05) { if $0 { seen = true } }
        } else {
            content.onAppear { seen = true }
        }
    }
}

/// One thumbnail, as wide as its shape says before it has loaded, so nothing moves when it does.
private struct PictureTile: View {
    @Environment(AppModel.self) private var model
    let source: ConversationSource
    let ref: Schemas.ImageRef
    let load: Bool
    let tap: () -> Void
    @State private var image: UIImage?
    @State private var failed = false

    private var width: CGFloat {
        guard let w = ref.width, let h = ref.height, w > 0, h > 0 else { return PictureStrip.height * 1.5 }
        return PictureStrip.height * min(max(CGFloat(w) / CGFloat(h), 0.5), 2)
    }

    var body: some View {
        Button(action: tap) {
            ZStack {
                Ink.fill
                if let image {
                    Image(uiImage: image).resizable().scaledToFill()
                } else {
                    Image(systemName: failed ? "exclamationmark.triangle" : "photo").foregroundStyle(Ink.mut)
                }
            }
            .frame(width: width, height: PictureStrip.height)
            .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(Ink.line))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("picture")
        .task(id: load) {
            guard load, image == nil, let hub = model.hub else { return }
            do {
                image = try await model.pictures.thumb(hub, source, ref)
                failed = false
            } catch {
                if !Task.isCancelled { failed = true }
            }
        }
    }
}

/// The pictures full screen: swipe between them, pinch or double-tap to zoom.
struct PictureViewer: View {
    @Environment(\.dismiss) private var dismiss
    let source: ConversationSource
    let images: [Schemas.ImageRef]
    @State var at: Int

    var body: some View {
        ZStack(alignment: .top) {
            Color.black.ignoresSafeArea()
            TabView(selection: $at) {
                ForEach(Array(images.enumerated()), id: \.element.id) { i, ref in
                    PicturePage(source: source, ref: ref).tag(i)
                }
            }
            .tabViewStyle(.page(indexDisplayMode: .never))
            .ignoresSafeArea()
            HStack {
                Button { dismiss() } label: {
                    Image(systemName: "xmark").font(.body.weight(.semibold))
                        .frame(width: 44, height: 44)
                        .background(.black.opacity(0.5), in: Circle())
                }
                .accessibilityLabel("Close")
                .accessibilityIdentifier("closePicture")
                Spacer()
                if images.count > 1 {
                    Text("\(at + 1) of \(images.count)").font(Face.meta)
                        .padding(.horizontal, 12).frame(height: 32)
                        .background(.black.opacity(0.5), in: Capsule())
                        .accessibilityIdentifier("pictureCount")
                }
            }
            .foregroundStyle(.white)
            .padding(.horizontal, 16)
        }
        .environment(\.colorScheme, .dark)
    }
}

private struct PicturePage: View {
    @Environment(AppModel.self) private var model
    let source: ConversationSource
    let ref: Schemas.ImageRef
    @State private var image: UIImage?
    @State private var error: String?
    @State private var tries = 0

    var body: some View {
        Group {
            if let image {
                ZoomImage(image: image).accessibilityIdentifier("pictureFull")
            } else if let error {
                VStack(spacing: 12) {
                    Text("Couldn't show this image: \(error)").font(Face.sub).foregroundStyle(.white).multilineTextAlignment(.center)
                    Button("Try again") { self.error = nil; tries += 1 }.font(Face.geist(16, .medium)).frame(minHeight: 44)
                }
                .padding(32)
            } else {
                ProgressView().tint(.white)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: tries) {
            guard image == nil, let hub = model.hub else { return }
            do { image = try await model.pictures.full(hub, source, ref) } catch {
                if !Task.isCancelled { self.error = error.localizedDescription }
            }
        }
    }
}

/// UIKit's own zooming: pinch, double-tap, and panning that hands over to the pager at the edges.
private struct ZoomImage: UIViewRepresentable {
    let image: UIImage

    func makeUIView(context: Context) -> ZoomView { ZoomView(image: image) }
    func updateUIView(_ view: ZoomView, context: Context) {}
}

private final class ZoomView: UIScrollView, UIScrollViewDelegate {
    private let picture: UIImageView
    private var fitted = CGSize.zero

    init(image: UIImage) {
        picture = UIImageView(image: image)
        super.init(frame: .zero)
        delegate = self
        maximumZoomScale = 6
        showsHorizontalScrollIndicator = false
        showsVerticalScrollIndicator = false
        contentInsetAdjustmentBehavior = .never
        picture.contentMode = .scaleAspectFit
        addSubview(picture)
        let twice = UITapGestureRecognizer(target: self, action: #selector(toggle))
        twice.numberOfTapsRequired = 2
        addGestureRecognizer(twice)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not from a nib") }

    override func layoutSubviews() {
        super.layoutSubviews()
        guard bounds.size != fitted else { return }
        fitted = bounds.size
        zoomScale = 1
        picture.frame = bounds
        contentSize = bounds.size
    }

    func viewForZooming(in scrollView: UIScrollView) -> UIView? { picture }

    @objc private func toggle(_ tap: UITapGestureRecognizer) {
        if zoomScale > 1 { return setZoomScale(1, animated: true) }
        let p = tap.location(in: picture)
        let size = CGSize(width: bounds.width / 3, height: bounds.height / 3)
        zoom(to: CGRect(x: p.x - size.width / 2, y: p.y - size.height / 2, width: size.width, height: size.height), animated: true)
    }
}

/// Settings › Images: the owner's yes to showing pictures, kept on the hub for every paired phone.
struct PictureSettingsSection: View {
    static let why = "Screenshots and files your agents looked at show in Conversation. Secrets in text are hidden, but a picture comes exactly as it is. Only your paired phones get them, and they aren’t stored on the hub or this phone."
    @Environment(AppModel.self) private var model
    @State private var error: String?

    var body: some View {
        if let on = model.pictures.on {
            SectionHead("Images")
            VStack(alignment: .leading, spacing: 8) {
                SwitchRow("Show images from agents", isOn: Binding(get: { on }, set: { now in
                    Task {
                        do { try await model.pictures.set(now, model.hub); error = nil } catch { self.error = error.localizedDescription }
                    }
                }))
                .accessibilityIdentifier("picturesToggle")
                Note(text: Self.why)
                if let error { Note(text: error, color: Ink.bad) }
            }
        }
    }
}
