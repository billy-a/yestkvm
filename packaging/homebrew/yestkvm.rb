cask "yestkvm" do
  version "0.1.0"
  sha256 "REPLACE_WITH_RELEASE_SHA256"

  url "https://github.com/yestkvm/yestkvm/releases/download/v#{version}/yestkvm-#{version}-macos-arm64.tar.gz"
  name "yestkvm"
  desc "Local-first open-source Rust Software KVM with Cross-PC Unified Alt+Tab"
  homepage "https://github.com/yestkvm/yestkvm"

  depends_on macos: ">= :ventura"

  app "yestkvm.app"
  binary "#{appdir}/yestkvm.app/Contents/MacOS/yestkvm-daemon"
  binary "#{appdir}/yestkvm.app/Contents/MacOS/yestkvm-cli"

  caveats <<~EOS
    Pre-notarization open-source builds are compiled cleanly by GitHub Actions without an
    Apple Developer ID signature ($0 cost). Before the first launch, clear quarantine once:

      xattr -cr /Applications/yestkvm.app

    Then grant ONLY:
      1. System Settings -> Privacy & Security -> Accessibility
      2. System Settings -> Privacy & Security -> Input Monitoring

    Screen Recording permission is NOT required (Unified Alt+Tab uses AXUIElement metadata).
    Default hotkey on macOS is Option+Tab to avoid conflicting with system Cmd+Tab.
  EOS
end
