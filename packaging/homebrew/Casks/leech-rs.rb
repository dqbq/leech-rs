# Homebrew cask for Leech (Rust port), macOS universal app
# bundle — TEMPLATE.
#
# The release workflow (.github/workflows/release.yml, publish
# job) substitutes the version and checksum placeholders from the
# release assets and attaches the result to the GitHub release
# as leech-rs-cask.rb. Publish that generated file by copying it
# to Casks/leech-rs.rb in the dqbq/homebrew-tap repository;
# users then install with:
#   brew install --cask dqbq/tap/leech-rs
# Do not publish this template as-is: its checksum is a
# placeholder (the next release is 0.4.0; TODO sha256 is filled
# by the workflow, never by hand).
# The in-app updater probes this token (CASK in
# src/engine/updates.rs) with `brew info --json=v2 --cask` and
# upgrades with `brew upgrade --cask`. The running copy
# classifies as a Homebrew cask install from its Caskroom path.

cask "leech-rs" do
  version "__VERSION__"
  sha256 "__SHA256_MACOS_ZIP__"

  url "https://github.com/dqbq/leech-rs/releases/download/v#{version}/leech-rs-#{version}-macos-universal.zip"
  name "Leech"
  desc "Disk explorer that maps what is eating your disk"
  homepage "https://github.com/dqbq/leech-rs"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: :ventura

  app "Leech.app"

  uninstall quit: "com.github.turjaun985123.leech-rs"

  # Paths Leech actually writes: the menu summary + singleton
  # lock under Application Support, the user LaunchAgent the
  # panel's Start-at-login toggle writes, and the
  # ~/Applications link --link-app creates. (The bundle id in
  # these paths predates the dqbq rename and is kept for
  # continuity; see docs/PARITY.md.)
  zap trash: [
    "~/Library/Application Support/com.github.turjaun985123.leech-rs",
    "~/Library/LaunchAgents/com.github.turjaun985123.leech-rs.menu.plist",
    "~/Applications/Leech.app",
  ]
end
