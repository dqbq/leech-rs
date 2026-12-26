# Homebrew formula for Leech (Rust port).
#
# Publish by copying this file to Formula/leech-rs.rb in the
# turjaun985123/homebrew-tap repository; users then install with:
#   brew install turjaun985123/tap/leech-rs
# The in-app updater probes this token (FORMULA in src/engine/updates.rs)
# with `brew info --json=v2` and upgrades with `brew upgrade`.
#
# Binary formula: installs the prebuilt release asset for the platform.
# macOS is arm64-only (no Intel asset is published); the zip contains
# Leech.app, whose executable is linked into bin so the running copy
# classifies as a Homebrew formula install (Cellar/opt path).
class LeechRs < Formula
  desc "Disk explorer that maps what is eating your disk"
  homepage "https://github.com/turjaun985123/leech-rs"
  version "0.2.1"
  license "MIT"

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    depends_on arch: :arm64
    depends_on macos: :ventura

    url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-macos-arm64.zip"
    sha256 "fe9bb0c8d9123ed2197e56a6dc851ed20e5664060d12c702ac36501d8298489d"
  end

  on_linux do
    on_intel do
      url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-linux-x86_64"
      sha256 "e8f9f701f581a4f62cf5fa531a2b3a21a2c44b7e60bb9b4cff051db5f818f47b"
    end

    on_arm do
      url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-linux-arm64"
      sha256 "08d6c9f5ef0a80e4b26a623c56ad8037b65918bbc8f8f8592d9e41b295c424a0"
    end
  end

  def install
    if OS.mac?
      bin.install "Leech.app/Contents/MacOS/leech-rs" => "leech-rs"
    else
      binary = Dir["leech-rs-#{version}-linux-*"].first
      odie "no Linux binary in release asset" if binary.nil?

      bin.install binary => "leech-rs"
    end
  end

  test do
    assert_match "leech", shell_output("#{bin}/leech-rs --help 2>&1", 0..255).downcase
  end
end
