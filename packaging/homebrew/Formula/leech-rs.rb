# Homebrew formula for Leech (Rust port).
#
# Publish by copying this file to Formula/leech-rs.rb in the
# turjaun985123/homebrew-tap repository; users then install with:
#   brew install turjaun985123/tap/leech-rs
# The in-app updater probes this token (FORMULA in src/engine/updates.rs)
# with `brew info --json=v2` and upgrades with `brew upgrade`.
#
# Binary formula: installs the prebuilt release asset for the platform.
# macOS is a universal (x86_64 + arm64) CLI tarball; the app bundle
# itself is the cask. The running copy classifies as a Homebrew
# formula install from its Cellar/opt path.
#
# sha256 values from the v0.3.0 release SHA256SUMS (verified
# by fresh download). Bump version + hashes together per release.

class LeechRs < Formula
  desc "Disk explorer that maps what is eating your disk"
  homepage "https://github.com/turjaun985123/leech-rs"
  version "0.3.0"
  license "MIT"

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    depends_on macos: :ventura

    url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-macos-universal.tar.gz"
    sha256 "fc9ebbe289909e32758ce3ccd6871e633ba695cc75836b6df300d8fb6e7303ee"
  end

  on_linux do
    on_intel do
      url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-linux-x86_64"
      sha256 "c9501b79a7fb3f51259a06933fbf563faabdec99d23590262bb1909fab93ab55"
    end

    on_arm do
      url "https://github.com/turjaun985123/leech-rs/releases/download/v#{version}/leech-rs-#{version}-linux-arm64"
      sha256 "fc61c26f184158519d16ea046762b3c47ae4fbf4160e2a86f14defe65396ee26"
    end
  end

  def install
    if OS.mac?
      bin.install "leech-rs"
    else
      binary = Dir["leech-rs-#{version}-linux-*"].first
      odie "no Linux binary in release asset" if binary.nil?

      bin.install binary => "leech-rs"
    end
  end

  test do
    assert_match "Usage: leech-rs", shell_output("#{bin}/leech-rs --help")
  end
end
