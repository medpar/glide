import UIKit
import UniformTypeIdentifiers

/// Ctrl, Alt, the Windows key (⌘ on a Mac) and Shift on the keyboard bar:
/// tapped, they hold for the next key.
enum Modifier: CaseIterable {
    case ctrl, alt, meta, shift

    var scancode: UInt16 {
        switch self {
        case .ctrl: Scancode.ctrl
        case .alt: Scancode.alt
        case .meta: Scancode.meta
        case .shift: Scancode.shift
        }
    }

    func title(_ p: HostPlatform) -> String {
        switch (self, p) {
        case (.ctrl, .mac): "⌃"
        case (.alt, .mac): "⌥"
        case (.shift, .mac): "⇧"
        case (.ctrl, _): "Ctrl"
        case (.alt, _): "Alt"
        case (.shift, _): "Shift"
        case (.meta, _): p.metaKey
        }
    }
}

/// Where the on-screen keyboard and the keyboard bar send what's typed.
protocol KeyboardTarget: AnyObject {
    /// Text typed on the on-screen keyboard, with the modifiers held on the bar.
    func typed(_ text: String, modifiers: Set<Modifier>)
    /// A key of the bar going down or up, with the modifiers held on the bar.
    func barKey(_ code: UInt16, down: Bool, modifiers: Set<Modifier>)
    func sendCtrlAltDel()
    /// Whether pasting sends this device's clipboard to the PC.
    var canPaste: Bool { get }
    /// Items from the Paste button or ⌘V.
    func paste(_ providers: [NSItemProvider])
    /// Hardware keyboard keys, whoever has the keyboard.
    func hardware(_ presses: Set<UIPress>, down: Bool) -> Bool
    func keyboardHidden()
}

/// Takes the on-screen keyboard's typing. Hidden: it exists to be the first
/// responder while the keyboard is up, and carries the keyboard bar.
final class KeyboardProxy: UIView, UIKeyInput, UITextInputTraits {
    weak var target: KeyboardTarget?
    let bar = KeyboardBar()

    override init(frame: CGRect) {
        super.init(frame: frame)
        bar.proxy = self
        pasteConfiguration = UIPasteConfiguration(acceptableTypeIdentifiers: Clipboard.acceptedTypes)
    }

    required init?(coder: NSCoder) { fatalError() }

    override var canBecomeFirstResponder: Bool { true }
    override var inputAccessoryView: UIView? { bar }

    override func resignFirstResponder() -> Bool {
        let done = super.resignFirstResponder()
        if done { target?.keyboardHidden() }
        return done
    }

    // UITextInputTraits: what's typed goes to the PC exactly as typed.
    var autocorrectionType = UITextAutocorrectionType.no
    var autocapitalizationType = UITextAutocapitalizationType.none
    var spellCheckingType = UITextSpellCheckingType.no
    var smartQuotesType = UITextSmartQuotesType.no
    var smartDashesType = UITextSmartDashesType.no
    var smartInsertDeleteType = UITextSmartInsertDeleteType.no
    var keyboardType = UIKeyboardType.default
    var keyboardAppearance = UIKeyboardAppearance.dark
    var returnKeyType = UIReturnKeyType.default
    var inlinePredictionType = UITextInlinePredictionType.no

    // Always "has text", so the delete key works on the PC's text.
    var hasText: Bool { true }

    func insertText(_ text: String) {
        target?.typed(text, modifiers: bar.takeModifiers())
    }

    func deleteBackward() {
        let mods = bar.takeModifiers()
        target?.barKey(Scancode.backspace, down: true, modifiers: mods)
        target?.barKey(Scancode.backspace, down: false, modifiers: mods)
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if target?.hardware(presses, down: true) != true { super.pressesBegan(presses, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if target?.hardware(presses, down: false) != true { super.pressesEnded(presses, with: event) }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if target?.hardware(presses, down: false) != true { super.pressesCancelled(presses, with: event) }
    }

    override func canPaste(_ itemProviders: [NSItemProvider]) -> Bool {
        target?.canPaste ?? false
    }

    override func paste(itemProviders: [NSItemProvider]) {
        target?.paste(itemProviders)
    }
}

/// The row above the on-screen keyboard: keys a phone keyboard lacks, the
/// modifiers, Ctrl+Alt+Del for Windows, Paste, and a key to put it away.
final class KeyboardBar: UIInputView {
    weak var proxy: KeyboardProxy?
    var platform: HostPlatform = .windows {
        didSet { if platform != oldValue { build() } }
    }
    private(set) var armed: Set<Modifier> = [] {
        didSet { refreshModifiers() }
    }

    private let stack = UIStackView()
    private let scroll = UIScrollView()
    private var modifierButtons: [Modifier: UIButton] = [:]
    private var repeatTimer: Timer?
    private let pasteControl: UIPasteControl = {
        var c = UIPasteControl.Configuration()
        c.displayMode = .iconOnly
        c.cornerStyle = .medium
        // Like the keys beside it, on the dark keyboard, but opaque: the system
        // only lets a legible paste control paste.
        let dark = UITraitCollection(userInterfaceStyle: .dark)
        c.baseBackgroundColor = UIColor.systemGray5.resolvedColor(with: dark)
        c.baseForegroundColor = UIColor.label.resolvedColor(with: dark)
        return UIPasteControl(configuration: c)
    }()

    init() {
        super.init(frame: CGRect(x: 0, y: 0, width: 320, height: 50), inputViewStyle: .keyboard)
        allowsSelfSizing = true
        translatesAutoresizingMaskIntoConstraints = false

        scroll.showsHorizontalScrollIndicator = false
        scroll.alwaysBounceHorizontal = true
        scroll.translatesAutoresizingMaskIntoConstraints = false
        stack.axis = .horizontal
        stack.spacing = 6
        stack.translatesAutoresizingMaskIntoConstraints = false
        scroll.addSubview(stack)

        let hide = UIButton(configuration: KeyboardBar.style(), primaryAction: UIAction(image: UIImage(systemName: "keyboard.chevron.compact.down")) { [weak self] _ in
            _ = self?.proxy?.resignFirstResponder()
        })
        hide.accessibilityLabel = "Hide Keyboard"
        // Paste and Hide stay at the end, whatever scrolls.
        let trailing = UIStackView(arrangedSubviews: [pasteControl, hide])
        trailing.axis = .horizontal
        trailing.spacing = 6
        trailing.translatesAutoresizingMaskIntoConstraints = false

        addSubview(scroll)
        addSubview(trailing)
        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: 50),
            scroll.leadingAnchor.constraint(equalTo: safeAreaLayoutGuide.leadingAnchor),
            scroll.topAnchor.constraint(equalTo: topAnchor),
            scroll.bottomAnchor.constraint(equalTo: bottomAnchor),
            scroll.trailingAnchor.constraint(equalTo: trailing.leadingAnchor, constant: -6),
            stack.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor, constant: 8),
            stack.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor, constant: -4),
            stack.centerYAnchor.constraint(equalTo: scroll.frameLayoutGuide.centerYAnchor),
            stack.heightAnchor.constraint(equalToConstant: 36),
            trailing.centerYAnchor.constraint(equalTo: centerYAnchor),
            trailing.heightAnchor.constraint(equalToConstant: 36),
            trailing.trailingAnchor.constraint(equalTo: safeAreaLayoutGuide.trailingAnchor, constant: -8),
            pasteControl.widthAnchor.constraint(equalToConstant: 44),
            hide.widthAnchor.constraint(equalToConstant: 44),
        ])
        build()
    }

    required init?(coder: NSCoder) { fatalError() }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        pasteControl.target = proxy
    }

    /// The modifiers held for this key, which then let go.
    func takeModifiers() -> Set<Modifier> {
        let m = armed
        if !m.isEmpty { armed = [] }
        return m
    }

    private static func style(filled: Bool = false) -> UIButton.Configuration {
        var c = filled ? UIButton.Configuration.filled() : .gray()
        c.cornerStyle = .medium
        c.contentInsets = NSDirectionalEdgeInsets(top: 4, leading: 10, bottom: 4, trailing: 10)
        // One line: the stack makes titles that can wrap share its width.
        c.titleLineBreakMode = .byClipping
        c.titleTextAttributesTransformer = UIConfigurationTextAttributesTransformer { a in
            var a = a
            a.font = UIFont.systemFont(ofSize: 15, weight: .medium)
            return a
        }
        return c
    }

    private func build() {
        pasteControl.isHidden = !Prefs.clipboard.sendsLocal
        stack.arrangedSubviews.forEach { $0.removeFromSuperview() }
        modifierButtons = [:]
        key("Esc", Scancode.esc)
        key("Tab", Scancode.tab, symbol: platform == .mac ? "arrow.right.to.line" : nil)
        for m in Modifier.allCases {
            let b = UIButton(configuration: KeyboardBar.style(), primaryAction: UIAction(title: m.title(platform)) { [weak self] _ in
                self?.toggle(m)
            })
            b.accessibilityIdentifier = "modifier-\(m)"
            modifierButtons[m] = b
            stack.addArrangedSubview(b)
        }
        key("Left", Scancode.left, symbol: "arrow.left", repeats: true)
        key("Up", Scancode.up, symbol: "arrow.up", repeats: true)
        key("Down", Scancode.down, symbol: "arrow.down", repeats: true)
        key("Right", Scancode.right, symbol: "arrow.right", repeats: true)
        if platform == .windows {
            let sas = UIButton(configuration: KeyboardBar.style(), primaryAction: UIAction(title: "Ctrl+Alt+Del") { [weak self] _ in
                guard let self else { return }
                _ = self.takeModifiers()
                self.proxy?.target?.sendCtrlAltDel()
            })
            sas.accessibilityIdentifier = "key-Ctrl+Alt+Del"
            stack.addArrangedSubview(sas)
        }
        key("Del", Scancode.delete, symbol: "delete.right", repeats: true)
        key("Home", Scancode.home)
        key("End", Scancode.end)
        key("PgUp", Scancode.pageUp, repeats: true)
        key("PgDn", Scancode.pageDown, repeats: true)
        for n in 1...12 { key("F\(n)", Scancode.function(n)) }
        refreshModifiers()
    }

    private func key(_ title: String, _ code: UInt16, symbol: String? = nil, repeats: Bool = false) {
        var c = KeyboardBar.style()
        if let symbol {
            c.image = UIImage(systemName: symbol, withConfiguration: UIImage.SymbolConfiguration(pointSize: 14, weight: .medium))
        } else {
            c.title = title
        }
        let b = UIButton(configuration: c)
        b.accessibilityLabel = title
        b.accessibilityIdentifier = "key-\(title)"
        var mods: Set<Modifier> = []
        b.addAction(UIAction { [weak self] _ in
            guard let self else { return }
            mods = self.takeModifiers()
            self.proxy?.target?.barKey(code, down: true, modifiers: mods)
            guard repeats else { return }
            self.repeatTimer?.invalidate()
            // Held, it repeats, as a key on a keyboard does.
            self.repeatTimer = Timer.scheduledTimer(withTimeInterval: 0.45, repeats: false) { [weak self] _ in
                self?.repeatTimer = Timer.scheduledTimer(withTimeInterval: 1.0 / 30, repeats: true) { [weak self] _ in
                    self?.proxy?.target?.barKey(code, down: true, modifiers: mods)
                }
            }
        }, for: .touchDown)
        b.addAction(UIAction { [weak self] _ in
            self?.repeatTimer?.invalidate()
            self?.repeatTimer = nil
            self?.proxy?.target?.barKey(code, down: false, modifiers: mods)
        }, for: [.touchUpInside, .touchUpOutside, .touchCancel])
        stack.addArrangedSubview(b)
    }

    private func toggle(_ m: Modifier) {
        if armed.contains(m) {
            armed.remove(m)
            // The Windows key tapped twice: pressed on its own, it opens Start.
            if m == .meta && platform != .mac {
                proxy?.target?.barKey(Scancode.meta, down: true, modifiers: [])
                proxy?.target?.barKey(Scancode.meta, down: false, modifiers: [])
            }
        } else {
            armed.insert(m)
        }
        UISelectionFeedbackGenerator().selectionChanged()
    }

    private func refreshModifiers() {
        for (m, b) in modifierButtons {
            var c = KeyboardBar.style(filled: armed.contains(m))
            c.title = m.title(platform)
            b.configuration = c
            b.accessibilityValue = armed.contains(m) ? "On" : "Off"
        }
    }
}
