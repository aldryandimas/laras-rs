cask "laras" do
  version "0.1.2"
  sha256 "9b0487f164620082b69c80262bd9789e1efc83b3d7b39bb8f1f79e3229d8752b"

  url "https://github.com/aldryandimas/laras-rs/releases/download/v#{version}/Laras-#{version}.zip"
  name "Laras"
  desc "Per-app volume mixer in the menu bar"
  homepage "https://github.com/aldryandimas/laras-rs"

  depends_on arch: :arm64
  depends_on macos: :sequoia

  app "Laras-rs.app", target: "Laras.app"

  # The app is signed ad-hoc and not notarized, so Gatekeeper would refuse the download.
  postflight do
    system_command "/usr/bin/xattr",
                   args: ["-dr", "com.apple.quarantine", "#{appdir}/Laras.app"]
  end

  zap trash: [
    "~/Library/Application Support/Laras-rs",
    "~/Library/Preferences/com.aldryandimas.LarasRs.plist",
  ]
end
