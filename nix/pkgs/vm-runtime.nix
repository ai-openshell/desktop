# SPDX-License-Identifier: Apache-2.0

# The frozen vm-runtime release. The VM driver links libkrun through Cargo and boots a separate
# guest kernel (the vm-kernel package), so only umoci is taken from the archive.
{
  fetchurl,
  lib,
  stdenv,
  zstd,
}:

let
  runtime =
    {
      x86_64-linux = {
        platform = "linux-x86_64";
        hash = "sha256-mZwSUhs9IZ0pPLxzVs4AbRLdYWkUlHwP4lmfsbeiUGw=";
        artifacts = [ "umoci" ];
      };
      aarch64-linux = {
        platform = "linux-aarch64";
        hash = "sha256-Yk5Rxn6JWxMu82Vkyx3eSAxh5/mnfUwcNDNeDIQJz4c=";
        artifacts = [ "umoci" ];
      };
    }
    .${stdenv.hostPlatform.system};
  archive = fetchurl {
    url = "https://github.com/ai-openshell/openshell/releases/download/vm-runtime/vm-runtime-${runtime.platform}.tar.zst";
    inherit (runtime) hash;
  };
in
stdenv.mkDerivation {
  name = "openshell-vm-runtime-${runtime.platform}";

  nativeBuildInputs = [ zstd ];
  dontUnpack = true;

  installPhase = ''
    runHook preInstall

    mkdir -p "$out"
    tar --extract --file ${archive} --directory "$out"
    mkdir -p "$out/compressed"
    for artifact in ${lib.escapeShellArgs runtime.artifacts}; do
      zstd -19 -T1 "$out/$artifact" -o "$out/compressed/$artifact.zst"
      test -s "$out/compressed/$artifact.zst"
      zstd --test --quiet "$out/compressed/$artifact.zst"
    done

    runHook postInstall
  '';
}
