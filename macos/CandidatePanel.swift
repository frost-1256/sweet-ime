import AppKit
import SwiftUI

/// Sizes of the candidate window, in points. DESIGN.md lists them under
/// "候補ウィンドウ（macOS）"; they follow the Windows window.
enum CandidateMetrics {
    static let fontSize: CGFloat = 15
    static let smallFontSize: CGFloat = 12
    static let rowHeight: CGFloat = 30
    static let padding: CGFloat = 4
    static let indexWidth: CGFloat = 28
    static let indexInset: CGFloat = 12
    static let textTrailing: CGFloat = 16
    static let footerHeight: CGFloat = 24
    static let footerTrailing: CGFloat = 10
    static let minWidth: CGFloat = 140
    static let maxWidth: CGFloat = 440
    static let cornerRadius: CGFloat = 8
    static let borderWidth: CGFloat = 1
    static let selectionInset: CGFloat = 2
    static let selectionRadius: CGFloat = 4
    static let barWidth: CGFloat = 3
    static let barInset: CGFloat = 9
    static let barRadius: CGFloat = 1.5
    /// Space between the text and the window.
    static let anchorGap: CGFloat = 4
    static let fade: TimeInterval = 0.09
    static let slide: TimeInterval = 0.07
    /// Showing again this soon after hiding skips the fade in.
    static let fadeSkip: TimeInterval = 0.6
}

/// The default theme's colors (crates/engine/src/theme.rs), following the
/// system appearance and accent color.
struct CandidatePalette {
    let background: Color
    let text: Color
    let sub: Color
    let selection: Color
    let border: Color
    let accent = Color(nsColor: .controlAccentColor)

    init(_ scheme: ColorScheme) {
        if scheme == .dark {
            background = Self.rgb(0x2c2c2c)
            text = Self.rgb(0xffffff)
            sub = Self.rgb(0xc5c5c5)
            selection = Self.rgb(0xffffff, 0.08)
            border = Self.rgb(0x404040)
        } else {
            background = Self.rgb(0xf9f9f9)
            text = Self.rgb(0x1a1a1a)
            sub = Self.rgb(0x5f5f5f)
            selection = Self.rgb(0x000000, 0.06)
            border = Self.rgb(0xe5e5e5)
        }
    }

    private static func rgb(_ hex: UInt32, _ opacity: Double = 1) -> Color {
        Color(
            .sRGB,
            red: Double((hex >> 16) & 0xff) / 255,
            green: Double((hex >> 8) & 0xff) / 255,
            blue: Double(hex & 0xff) / 255,
            opacity: opacity)
    }
}

/// What the candidate window shows. The panel updates it; the view draws it.
final class CandidateModel: ObservableObject {
    @Published var candidates: [String] = []
    /// The highlighted row while converting; nil for predictions.
    @Published var selected: Int?
    /// "3 / 12" while converting, "Tab" for predictions.
    @Published var footer: String?
    @Published var width: CGFloat = CandidateMetrics.minWidth
    var choose: (Int) -> Void = { _ in }
}

struct CandidateListView: View {
    @ObservedObject var model: CandidateModel
    @Environment(\.colorScheme) private var colorScheme
    @Namespace private var selection

    var body: some View {
        let palette = CandidatePalette(colorScheme)
        let shape = RoundedRectangle(cornerRadius: CandidateMetrics.cornerRadius, style: .continuous)
        VStack(alignment: .leading, spacing: 0) {
            ForEach(Array(model.candidates.enumerated()), id: \.offset) { index, text in
                row(index, text, palette)
            }
            if let footer = model.footer {
                Text(footer)
                    .font(.system(size: CandidateMetrics.smallFontSize).monospacedDigit())
                    .foregroundStyle(palette.sub)
                    .padding(.trailing, CandidateMetrics.footerTrailing)
                    .frame(maxWidth: .infinity, alignment: .trailing)
                    .frame(height: CandidateMetrics.footerHeight)
                    .accessibilityLabel(footer)
            }
        }
        .padding(CandidateMetrics.padding)
        .frame(width: model.width, alignment: .topLeading)
        .background(shape.fill(palette.background))
        .overlay(shape.strokeBorder(palette.border, lineWidth: CandidateMetrics.borderWidth))
        .clipShape(shape)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("変換候補")
    }

    private func row(_ index: Int, _ text: String, _ palette: CandidatePalette) -> some View {
        let isSelected = index == model.selected
        return HStack(spacing: 0) {
            // Digits are typed as text while composing, so predictions are not numbered.
            Text(model.selected == nil ? "" : "\(index + 1)")
                .font(.system(size: CandidateMetrics.smallFontSize).monospacedDigit())
                .foregroundStyle(palette.sub)
                .padding(.leading, CandidateMetrics.indexInset)
                .frame(width: CandidateMetrics.indexWidth, alignment: .leading)
            Text(text)
                .font(.system(size: CandidateMetrics.fontSize))
                .foregroundStyle(palette.text)
                .lineLimit(1)
                .truncationMode(.tail)
            Spacer(minLength: CandidateMetrics.textTrailing)
        }
        .frame(height: CandidateMetrics.rowHeight)
        .background {
            if isSelected {
                SelectionPill(palette: palette)
                    .matchedGeometryEffect(id: "selection", in: selection)
            }
        }
        .contentShape(Rectangle())
        .onTapGesture { model.choose(index) }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(text)
        .accessibilityAddTraits(isSelected ? [.isButton, .isSelected] : .isButton)
        .accessibilityAction { model.choose(index) }
    }
}

/// The highlighted row: a soft pill with an accent bar on its left.
private struct SelectionPill: View {
    let palette: CandidatePalette

    var body: some View {
        ZStack(alignment: .leading) {
            RoundedRectangle(cornerRadius: CandidateMetrics.selectionRadius, style: .continuous)
                .fill(palette.selection)
                .padding(.vertical, CandidateMetrics.selectionInset)
            RoundedRectangle(cornerRadius: CandidateMetrics.barRadius, style: .continuous)
                .fill(palette.accent)
                .frame(width: CandidateMetrics.barWidth)
                .padding(.vertical, CandidateMetrics.barInset)
        }
    }
}

/// The window's size for candidates whose widest text is `textWidth` wide.
func candidatePanelSize(textWidth: CGFloat, rows: Int, footer: Bool) -> NSSize {
    let m = CandidateMetrics.self
    let width = min(m.maxWidth, max(m.minWidth, ceil(textWidth) + m.indexWidth + m.textTrailing + 2 * m.padding))
    let height = CGFloat(rows) * m.rowHeight + (footer ? m.footerHeight : 0) + 2 * m.padding
    return NSSize(width: width, height: height)
}

/// Places the window below the text, or above it when there is no room,
/// inside the screen's visible frame.
func candidatePanelFrame(size: NSSize, anchor: NSRect, screen: NSRect) -> NSRect {
    let width = min(screen.width, size.width)
    let height = min(screen.height, size.height)
    let x = max(screen.minX, min(anchor.minX, screen.maxX - width))
    var y = anchor.minY - CandidateMetrics.anchorGap - height
    if y < screen.minY { y = anchor.maxY + CandidateMetrics.anchorGap }
    y = max(screen.minY, min(y, screen.maxY - height))
    return NSRect(x: x, y: y, width: width, height: height)
}

private func textWidth(_ candidates: [String]) -> CGFloat {
    let attributes: [NSAttributedString.Key: Any] = [
        .font: NSFont.systemFont(ofSize: CandidateMetrics.fontSize)
    ]
    return candidates.map { ($0 as NSString).size(withAttributes: attributes).width }.max() ?? 0
}

/// Takes the first click without activating the panel, so clicking a
/// candidate does not take focus from the app being typed in.
final class CandidateHostingView: NSHostingView<CandidateListView> {
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool {
        true
    }
}

/// A floating, non-activating window that lists the candidates.
final class CandidatePanel: NSPanel {
    let model = CandidateModel()
    private var measured: [String] = []
    private var measuredWidth: CGFloat = 0
    private var hiding = false
    private var hideGeneration: UInt64 = 0
    private var hiddenAt: Date?

    convenience init(selection: @escaping (Int) -> Void) {
        self.init(
            contentRect: .zero, styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered, defer: true)
        level = .statusBar
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
        hidesOnDeactivate = false
        isReleasedWhenClosed = false
        isOpaque = false
        backgroundColor = .clear
        hasShadow = true
        model.choose = { [weak self] row in
            if self?.isShowing == true { selection(row) }
        }
        let host = CandidateHostingView(rootView: CandidateListView(model: model))
        host.sizingOptions = []
        contentView = host
    }

    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    /// Visible and not fading out.
    var isShowing: Bool { isVisible && !hiding }

    func show(candidates: [String], selected: Int?, footer: String?, anchor: NSRect) {
        let point = NSPoint(x: anchor.midX, y: anchor.midY)
        guard !candidates.isEmpty,
            let screen = NSScreen.screens.first(where: { $0.frame.contains(point) })
                ?? NSScreen.screens.min(by: { a, b in
                    let dxA = max(a.frame.minX - point.x, 0, point.x - a.frame.maxX)
                    let dyA = max(a.frame.minY - point.y, 0, point.y - a.frame.maxY)
                    let dxB = max(b.frame.minX - point.x, 0, point.x - b.frame.maxX)
                    let dyB = max(b.frame.minY - point.y, 0, point.y - b.frame.maxY)
                    return (dxA * dxA + dyA * dyA) < (dxB * dxB + dyB * dyB)
                })
                ?? NSScreen.main
        else {
            hide()
            return
        }
        if candidates != measured {
            measured = candidates
            measuredWidth = textWidth(candidates)
        }
        let size = candidatePanelSize(textWidth: measuredWidth, rows: candidates.count, footer: footer != nil)
        let frame = candidatePanelFrame(size: size, anchor: anchor, screen: screen.visibleFrame)
        if model.candidates != candidates || model.width != frame.width {
            // A new list, or the window's size: shown at once, without animation.
            var transaction = Transaction()
            transaction.disablesAnimations = true
            withTransaction(transaction) {
                model.candidates = candidates
                model.width = frame.width
                model.selected = selected
                model.footer = footer
            }
        } else if model.selected != selected || model.footer != footer {
            // Only the selection bar moves.
            withAnimation(.easeOut(duration: CandidateMetrics.slide)) {
                model.selected = selected
                model.footer = footer
            }
        }
        if self.frame != frame {
            setFrame(frame, display: false)
            // The shadow follows the drawn shape once SwiftUI has drawn it.
            DispatchQueue.main.async { [weak self] in self?.invalidateShadow() }
        }
        if !isShowing { fadeIn() }
    }

    private var reduceMotion: Bool {
        NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
    }

    private func fadeIn() {
        hiding = false
        hideGeneration &+= 1
        let skip = reduceMotion || hiddenAt.map { Date().timeIntervalSince($0) < CandidateMetrics.fadeSkip } == true
        if !isVisible {
            alphaValue = skip ? 1 : 0
            orderFrontRegardless()
        }
        if skip {
            NSAnimationContext.runAnimationGroup { context in
                context.duration = 0
                animator().alphaValue = 1
            }
            alphaValue = 1
            return
        }
        NSAnimationContext.runAnimationGroup { context in
            context.duration = CandidateMetrics.fade
            animator().alphaValue = 1
        }
    }

    func hide(animated: Bool = true) {
        guard isVisible else { return }
        if !animated || reduceMotion {
            hiding = false
            hideGeneration &+= 1
            hiddenAt = Date()
            orderOut(nil)
            return
        }
        guard !hiding else { return }
        hiding = true
        hideGeneration &+= 1
        let gen = hideGeneration
        hiddenAt = Date()
        NSAnimationContext.runAnimationGroup({ context in
            context.duration = CandidateMetrics.fade
            animator().alphaValue = 0
        }, completionHandler: { [weak self] in
            // Showing again during the fade cancels the hide.
            guard let self, self.hiding, self.hideGeneration == gen else { return }
            self.hiding = false
            self.orderOut(nil)
        })
    }
}

/// Shows the panel off-line for CI: checks selection, clicks and resizing,
/// then writes the list in the light and dark appearances to `path`.
@MainActor
func candidatePanelPreview(path: String) -> Bool {
    _ = NSApplication.shared
    guard let screen = NSScreen.main else {
        fputs("A screen is required for the candidate panel preview.\n", stderr)
        return false
    }
    var clicked: Int?
    let panel = CandidatePanel { clicked = $0 }
    let visible = screen.visibleFrame
    let anchor = NSRect(x: visible.midX, y: visible.midY, width: 1, height: 20)
    let candidates = ["仮名", "かな", "カナ", "仮名文字", "かな文字"]
    panel.show(candidates: candidates, selected: 0, footer: "1 / 5", anchor: anchor)
    guard panel.isShowing, !panel.isKeyWindow else { return false }
    let initialHeight = panel.frame.height
    panel.show(candidates: candidates, selected: 1, footer: "2 / 5", anchor: anchor)
    guard panel.model.candidates == candidates, panel.model.selected == 1 else { return false }
    panel.model.choose(1)
    guard clicked == 1 else { return false }
    panel.show(candidates: ["仮名"], selected: 0, footer: "1 / 1", anchor: anchor)
    guard panel.frame.height < initialHeight else { return false }
    panel.show(candidates: candidates, selected: 1, footer: "2 / 5", anchor: anchor)
    panel.hide(animated: false)
    guard !panel.isVisible else { return false }

    let preview = HStack(alignment: .top, spacing: 24) {
        CandidateListView(model: panel.model).environment(\.colorScheme, .light)
        CandidateListView(model: panel.model).environment(\.colorScheme, .dark)
    }
    .padding(24)
    .background(Color.gray)
    let renderer = ImageRenderer(content: preview)
    renderer.scale = 2
    guard let image = renderer.cgImage else { return false }
    let bitmap = NSBitmapImageRep(cgImage: image)
    guard let png = bitmap.representation(using: .png, properties: [:]) else { return false }
    return (try? png.write(to: URL(fileURLWithPath: path))) != nil
}
