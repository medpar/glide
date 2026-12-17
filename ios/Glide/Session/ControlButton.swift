import UIKit

/// The one control on screen during a session: a small round button that can
/// be dragged to either side. Its menu has the keyboard, the input mode, keys
/// a phone can't type and Disconnect.
final class ControlButton: UIButton {
    static let size: CGFloat = 44

    /// The menu's items, made each time it opens.
    var items: () -> [UIMenuElement] = { [] }
    var title: () -> String = { "" }
    var subtitle: () -> String? = { nil }
    /// The menu is about to open (true) or close (false).
    var menuShown: (Bool) -> Void = { _ in }

    /// Which side of the screen, and how far down it (0 top, 1 bottom); kept between sessions.
    private var onLeft = UserDefaults.standard.bool(forKey: "controlOnLeft")
    private var height = UserDefaults.standard.object(forKey: "controlHeight") as? CGFloat ?? 0.3
    private var dragStart = CGPoint.zero
    private var fade: DispatchWorkItem?

    init() {
        super.init(frame: CGRect(x: 0, y: 0, width: ControlButton.size, height: ControlButton.size))
        var c = UIButton.Configuration.plain()
        c.image = UIImage(systemName: "ellipsis", withConfiguration: UIImage.SymbolConfiguration(pointSize: 17, weight: .semibold))
        c.baseForegroundColor = .white
        c.background.visualEffect = UIBlurEffect(style: .systemThinMaterialDark)
        c.background.cornerRadius = ControlButton.size / 2
        c.background.strokeColor = UIColor.white.withAlphaComponent(0.18)
        c.background.strokeWidth = 0.5
        configuration = c
        accessibilityLabel = "Session"
        accessibilityIdentifier = "session-menu"
        showsMenuAsPrimaryAction = true
        menu = UIMenu(children: [UIDeferredMenuElement.uncached { [weak self] done in
            guard let self else { return done([]) }
            done([UIMenu(title: self.subtitle().map { "\(self.title())\n\($0)" } ?? self.title(), options: .displayInline, children: self.items())])
        }])
        addAction(UIAction { [weak self] _ in self?.menuShown(true) }, for: .menuActionTriggered)
        addGestureRecognizer(UIPanGestureRecognizer(target: self, action: #selector(dragged(_:))))
        alpha = 0.6
    }

    required init?(coder: NSCoder) { fatalError() }

    override func menuAttachmentPoint(for configuration: UIContextMenuConfiguration) -> CGPoint {
        CGPoint(x: bounds.midX, y: bounds.midY)
    }

    override func contextMenuInteraction(_ interaction: UIContextMenuInteraction, willDisplayMenuFor configuration: UIContextMenuConfiguration, animator: (any UIContextMenuInteractionAnimating)?) {
        super.contextMenuInteraction(interaction, willDisplayMenuFor: configuration, animator: animator)
        wake()
    }

    override func contextMenuInteraction(_ interaction: UIContextMenuInteraction, willEndFor configuration: UIContextMenuConfiguration, animator: (any UIContextMenuInteractionAnimating)?) {
        super.contextMenuInteraction(interaction, willEndFor: configuration, animator: animator)
        menuShown(false)
    }

    /// Places it on its side within `area` (the part of the screen that can be seen).
    func place(in area: CGRect) {
        guard area.width > ControlButton.size, area.height > ControlButton.size else { return }
        let x = onLeft ? area.minX + 8 : area.maxX - ControlButton.size - 8
        let y = area.minY + 8 + height * max(0, area.height - ControlButton.size - 16)
        frame = CGRect(x: x, y: y, width: ControlButton.size, height: ControlButton.size)
    }

    /// Fully visible for a moment, then faded so it doesn't hide the PC's screen.
    func wake() {
        fade?.cancel()
        alpha = 1
        let work = DispatchWorkItem { [weak self] in
            UIView.animate(withDuration: 0.4) { self?.alpha = 0.6 }
        }
        fade = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 2.5, execute: work)
    }

    @objc private func dragged(_ g: UIPanGestureRecognizer) {
        guard let parent = superview else { return }
        switch g.state {
        case .began:
            dragStart = center
            wake()
        case .changed:
            let t = g.translation(in: parent)
            center = CGPoint(x: dragStart.x + t.x, y: dragStart.y + t.y)
        case .ended, .cancelled:
            let area = (parent as? SessionView)?.visibleArea ?? parent.safeAreaLayoutGuide.layoutFrame
            onLeft = center.x < area.midX
            height = min(1, max(0, (center.y - area.minY - 8 - ControlButton.size / 2) / max(1, area.height - ControlButton.size - 16)))
            UserDefaults.standard.set(onLeft, forKey: "controlOnLeft")
            UserDefaults.standard.set(height, forKey: "controlHeight")
            UIView.animate(withDuration: 0.25, delay: 0, usingSpringWithDamping: 0.8, initialSpringVelocity: 0) {
                self.place(in: area)
            }
            wake()
        default:
            break
        }
    }
}
