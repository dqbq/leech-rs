# Homebrew cask for Leech (Rust port), macOS arm64 app bundle.
#
# Publish by copying this file to Casks/leech-rs.rb in the
# turjaun985123/homebrew-tap repository; users then install with:
#   brew install --cask turjaun985123/tap/leech-rs
# The in-app updater probes this token (CASK in src/engine/updates.rs)
# with `brew info --json=v2 --cask` and upgrades with
# `brew upgrade --cask`. The running copy classifies as a Homebrew cask
# install from its Caskroom path.
cask "leech-rs" do
  version "0.2.1"
  sha256 "fe9bb0c8d9123ed2197e56a6dc851ed20e5664060d12c702ac36501d8298489d"

  url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-macos-arm64.zip"
  name "Leech"
  desc "Disk explorer that maps what is eating your disk"
  homepage "https://github.com/turjaun985123/leech-rs"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on arch: :arm64
  depends_on macos: :ventura

  app "Leech.app"

  uninstall quit: "com.github.turjaun985123.leech-rs"

  zap trash: [
    "~/Library/Caches/leech-rs",
    "~/.config/leech-rs",
  ]
end
