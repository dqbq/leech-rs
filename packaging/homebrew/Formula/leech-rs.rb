# Homebrew formula for Leech (Rust port) — TEMPLATE.
#
# The release workflow (.github/workflows/release.yml, publish
# job) substitutes the version and checksum placeholders
# from the release assets and attaches the result to the GitHub
# release as leech-rs-formula.rb. Publish that generated file by
# copying it to Formula/leech-rs.rb in the dqbq/homebrew-tap
# repository; users then install with:
#   brew install dqbq/tap/leech-rs
# Do not publish this template as-is: its checksums are
# placeholders (the next release is 0.4.0; TODO sha256 values are
# filled by the workflow, never by hand).
# The in-app updater probes this token (FORMULA in
# src/engine/updates.rs) with `brew info --json=v2` and upgrades
# with `brew upgrade`.
#
# Binary formula: installs the prebuilt release asset for the
# platform. macOS is a universal (x86_64 + arm64) CLI tarball;
# the app bundle itself is the cask. The running copy classifies
# as a Homebrew formula install from its Cellar/opt path.

class LeechRs < Formula
  desc "Disk explorer that maps what is eating your disk"
  homepage "https://github.com/dqbq/leech-rs"
  version "__VERSION__"
  license "MIT"

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    depends_on macos: :ventura

    url "https://github.com/dqbq/leech-rs/releases/download/v#{version}/leech-rs-#{version}-macos-universal.tar.gz"
    sha256 "__SHA256_MACOS_TARBALL__"
  end

  on_linux do
    # The Linux assets are glibc binaries built on Ubuntu 24.04
    # (glibc 2.39 floor) linked against system Wayland/X11/
    # xkbcommon/fontconfig/Vulkan libraries. Homebrew does not
    # provide those; they must come from the distro (see caveats).
    on_intel do
      url "https://github.com/dqbq/leech-rs/releases/download/v#{version}/leech-rs-#{version}-linux-x86_64"
      sha256 "__SHA256_LINUX_X86_64__"
    end

    on_arm do
      url "https://github.com/dqbq/leech-rs/releases/download/v#{version}/leech-rs-#{version}-linux-arm64"
      sha256 "__SHA256_LINUX_ARM64__"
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

  def caveats
    return unless OS.linux?

    <<~EOS
      The Linux binary needs glibc 2.39 or newer, a Vulkan driver,
      a Wayland or X11 session, and the system libraries
      libwayland-client0, libxkbcommon0, libxkbcommon-x11-0,
      libvulkan1, libfontconfig1, libx11-xcb1, libxcb1,
      libxcb-randr0 and libxcb-xfixes0 (Debian/Ubuntu names).
      Run `ldd #{bin}/leech-rs` to see what your system is missing.
    EOS
  end

  test do
    assert_match "Usage: leech-rs", shell_output("#{bin}/leech-rs --help")
  end
end
