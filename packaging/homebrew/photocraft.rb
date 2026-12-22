cask "photocraft" do
  version "@VERSION@"
  sha256 "@SHA256@"

  url "https://github.com/storytold/photocraft/releases/download/v#{version}/photocraft-#{version}-macos-universal.dmg"
  name "PhotoCraft"
  desc "Native layered image editor with PSD support"
  homepage "https://getartcraft.com/apps/photocraft"

  depends_on macos: ">= :big_sur"
  app "PhotoCraft.app"
end
