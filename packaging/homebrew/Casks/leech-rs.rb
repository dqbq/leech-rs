# Homebrew cask for Leech (Rust port), macOS universal app bundle.
#
# Publish by copying this file to Casks/leech-rs.rb in the
# turjaun985123/homebrew-tap repository; users then install with:
#   brew install --cask turjaun985123/tap/leech-rs
# The in-app updater probes this token (CASK in src/engine/updates.rs)
# with `brew info --json=v2 --cask` and upgrades with
# `brew upgrade --cask`. The running copy classifies as a Homebrew cask
# install from its Caskroom path.
#
# RELEASE BUMP: version below is 0.3.0 but the sha256 is a
# PLACEHOLDER, not a real checksum. After the v0.3.0 release is
# published, replace the REPLACE_ME_* string with the matching
# line from the release's SHA256SUMS before copying to the tap.
# The bundle is ad-hoc signed, not Developer ID signed or
# notarized; Gatekeeper quarantine handling stays the user's
# right-click -> Open (see the release notes).
cask "leech-rs" do
  version "0.3.0"
  sha256 "REPLACE_ME_WITH_SHA256SUMS_leech-rs-0.3.0-macos-universal.zip"

  url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-macos-universal.zip"
  name "Leech"
  desc "Disk explorer that maps what is eating your disk"
  homepage "https://github.com/turjaun985123/leech-rs"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: :ventura

  app "Leech.app"

  uninstall quit: "com.github.turjaun985123.leech-rs"

  zap trash: [
    "~/Library/Caches/leech-rs",
    "~/.config/leech-rs",
  ]
end
