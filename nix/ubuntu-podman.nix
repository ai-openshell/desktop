# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Ubuntu 24.04 with the distribution's own Podman (4.9.3), for the conformance and driver suites:
# bases and features for OpenShell's tmachine module, built with OpenShell's tmachineLib. Podman
# runs containers with crun or runc, and the package prefers crun unless runc is installed, as on
# a host that also runs Docker, so there is a base of each.
#
# The packages are the release pocket's, pinned by hash and installed by dpkg over the cloud
# image (tmachineLib.mkPackageLayer). The lists are the packages plus the dependencies the cloud
# image lacks (release-20260826); the release pocket stays in the archive pool, where a security
# update's version does not.
{
  pkgs,
  tmachineLib,
  bases,
}:
let
  inherit (pkgs) lib;
  isAarch64 = pkgs.stdenv.hostPlatform.isAarch64;
  archName = if isAarch64 then "arm64" else "amd64";
  mirror =
    if isAarch64 then "http://ports.ubuntu.com/ubuntu-ports" else "http://archive.ubuntu.com/ubuntu";
  pick =
    hash:
    if builtins.isString hash then
      hash
    else if isAarch64 then
      hash.aarch64
    else
      hash.x86_64;

  # `path` has `@` where the architecture goes; a package for all architectures has none.
  deb =
    name: version: path: hash:
    pkgs.fetchurl {
      # A store name can't hold `~` or `:`, which versions do.
      name = "${name}_${builtins.replaceStrings [ "~" ":" ] [ "_" "_" ] version}_${archName}.deb";
      url = "${mirror}/${builtins.replaceStrings [ "@" ] [ archName ] path}";
      sha256 = pick hash;
    };

  crunDebs = [
    (deb "aardvark-dns" "1.4.0-5" "pool/universe/a/aardvark-dns/aardvark-dns_1.4.0-5_@.deb" {
      aarch64 = "48d43afef355fb434291cf9574fd971ba5027ba4dfdedba878cae5e2a91f24cb";
      x86_64 = "658b07957bd126eab07c0227b30fb833d9e1c9f70cdb2ca5dc5c53801324d3ed";
    })
    (deb "catatonit" "0.1.7-1" "pool/universe/c/catatonit/catatonit_0.1.7-1_@.deb" {
      aarch64 = "88297d85507947c35d39eac97924728cd5472708731c43ce5f4bd17088c77a45";
      x86_64 = "fb815ec9de328c7e36c7a98354882160693af92d9f00ecaf9028ce8862622d3d";
    })
    (deb "conmon" "2.1.10+ds1-1build2" "pool/universe/c/conmon/conmon_2.1.10+ds1-1build2_@.deb" {
      aarch64 = "437296a4a64a98bb533b46924c86161cb7f0164d5ae7b9ab9a5500be1355ce1b";
      x86_64 = "4bf1eebadfd32246d01e35ccd96d4c73af5103dfa4384a851b7b9b25401802db";
    })
    (deb "crun" "1.14.1-1" "pool/universe/c/crun/crun_1.14.1-1_@.deb" {
      aarch64 = "16b5215f56ff1e8143b1af8d6ad390ba7ba61824532078a90679c3c6db78bc8d";
      x86_64 = "2263368dabe3d126189dffd9da7cc31159d8766c9a9a2e3ca8231ad3fcc11109";
    })
    (deb "fuse-overlayfs" "1.13-1" "pool/universe/f/fuse-overlayfs/fuse-overlayfs_1.13-1_@.deb" {
      aarch64 = "ac736d33ecba71d99f35be2e6c9d4ec5cdbf135dccabe2b139a170d430d5e6a0";
      x86_64 = "627033f1e3f6534165aba934f16fb5b1f25544ba9d79088c70087cde8b27cc42";
    })
    (deb "golang-github-containers-common" "0.57.4+ds1-2"
      "pool/universe/g/golang-github-containers-common/golang-github-containers-common_0.57.4+ds1-2_all.deb"
      "4bdf6cfb9d301d2d679b26e7a92a972245b54bb648e8f751074f5baf43afd72f"
    )
    (deb "golang-github-containers-image" "5.29.2-2"
      "pool/universe/g/golang-github-containers-image/golang-github-containers-image_5.29.2-2_all.deb"
      "2059cd3836a417d2e770b810c507b9d29aa4e32759650138c6c8704c24749772"
    )
    (deb "libslirp0" "4.7.0-1ubuntu3" "pool/main/libs/libslirp/libslirp0_4.7.0-1ubuntu3_@.deb" {
      aarch64 = "cb0a0edb10e123432987cc57c7728dd3cb934d56d7050310ebccf904837c876d";
      x86_64 = "1da5239a2829ad5e91da02e8a56fd3cb8cff116e7adafeb07f9c9d6e7804f0f3";
    })
    (deb "libsubid4" "1:4.13+dfsg1-4ubuntu3" "pool/main/s/shadow/libsubid4_4.13+dfsg1-4ubuntu3_@.deb" {
      aarch64 = "e8a3a9442b755d75a6205bb0b5d4df108afb32b22efcb5bbae6ca33eb71e98e6";
      x86_64 = "1481997623efd28f9cfaed3f16041307545288d29d0ecf4bb90fb0c7d4f559bc";
    })
    (deb "libyajl2" "2.1.0-5build1" "pool/main/y/yajl/libyajl2_2.1.0-5build1_@.deb" {
      aarch64 = "521e80ea03413dcd29277cd85e42305be3115fead2ce150570290a09d8e13b83";
      x86_64 = "faa268c632f7d2931509cf7b8b7ddd810aa775adc26ead88ea158e2ede5208f8";
    })
    (deb "netavark" "1.4.0-4" "pool/universe/n/netavark/netavark_1.4.0-4_@.deb" {
      aarch64 = "75d9e7919010769587372b751daa9ec60d32e3a0d263a4fdd2913f4bd1b9f2ba";
      x86_64 = "108681d08b9e81122adc95bc102a797bbd2d622c5071f4b51b6cfe67fa258be1";
    })
    (deb "passt" "0.0~git20240220.1e6f92b-1"
      "pool/universe/p/passt/passt_0.0~git20240220.1e6f92b-1_@.deb"
      {
        aarch64 = "5aadbb0812a14865eaf5c76e4babc058d9650f0258706b1d8f20560c43b9943c";
        x86_64 = "de07c44dcae84b58107cdf47e58f7d6ca2fdd466b193a10aea8a7115cf97bead";
      }
    )
    (deb "podman" "4.9.3+ds1-1build2" "pool/universe/libp/libpod/podman_4.9.3+ds1-1build2_@.deb" {
      aarch64 = "f2143f586831eded5109f063e88ecbaf4ead69c74841aa9f4d9521bc85db1fd0";
      x86_64 = "90c8b1120e60b6c8ea1ffcf473beb4de4602fff5e044b69f03adc4b3b63d969a";
    })
    (deb "slirp4netns" "1.2.1-1build2" "pool/universe/s/slirp4netns/slirp4netns_1.2.1-1build2_@.deb" {
      aarch64 = "c6d849427b983460007d2223788deeb46ce1afd6657307b00f39834db407ebac";
      x86_64 = "3fc72a72a376a3ad3b439434bc87d89d245f9d54a1d540e8a06b74d4e2385e0a";
    })
    (deb "uidmap" "1:4.13+dfsg1-4ubuntu3" "pool/main/s/shadow/uidmap_4.13+dfsg1-4ubuntu3_@.deb" {
      aarch64 = "737cf3f56c55e91c5da1b13c5d6241d5c5f252038855befb391fdb229514a857";
      x86_64 = "dc9a4a1b142812a951a2b2f68f774dc69acaabc85219caa2b04a750d75e01af9";
    })
  ];

  runcDebs = [
    (deb "aardvark-dns" "1.4.0-5" "pool/universe/a/aardvark-dns/aardvark-dns_1.4.0-5_@.deb" {
      aarch64 = "48d43afef355fb434291cf9574fd971ba5027ba4dfdedba878cae5e2a91f24cb";
      x86_64 = "658b07957bd126eab07c0227b30fb833d9e1c9f70cdb2ca5dc5c53801324d3ed";
    })
    (deb "catatonit" "0.1.7-1" "pool/universe/c/catatonit/catatonit_0.1.7-1_@.deb" {
      aarch64 = "88297d85507947c35d39eac97924728cd5472708731c43ce5f4bd17088c77a45";
      x86_64 = "fb815ec9de328c7e36c7a98354882160693af92d9f00ecaf9028ce8862622d3d";
    })
    (deb "conmon" "2.1.10+ds1-1build2" "pool/universe/c/conmon/conmon_2.1.10+ds1-1build2_@.deb" {
      aarch64 = "437296a4a64a98bb533b46924c86161cb7f0164d5ae7b9ab9a5500be1355ce1b";
      x86_64 = "4bf1eebadfd32246d01e35ccd96d4c73af5103dfa4384a851b7b9b25401802db";
    })
    (deb "fuse-overlayfs" "1.13-1" "pool/universe/f/fuse-overlayfs/fuse-overlayfs_1.13-1_@.deb" {
      aarch64 = "ac736d33ecba71d99f35be2e6c9d4ec5cdbf135dccabe2b139a170d430d5e6a0";
      x86_64 = "627033f1e3f6534165aba934f16fb5b1f25544ba9d79088c70087cde8b27cc42";
    })
    (deb "golang-github-containers-common" "0.57.4+ds1-2"
      "pool/universe/g/golang-github-containers-common/golang-github-containers-common_0.57.4+ds1-2_all.deb"
      "4bdf6cfb9d301d2d679b26e7a92a972245b54bb648e8f751074f5baf43afd72f"
    )
    (deb "golang-github-containers-image" "5.29.2-2"
      "pool/universe/g/golang-github-containers-image/golang-github-containers-image_5.29.2-2_all.deb"
      "2059cd3836a417d2e770b810c507b9d29aa4e32759650138c6c8704c24749772"
    )
    (deb "libslirp0" "4.7.0-1ubuntu3" "pool/main/libs/libslirp/libslirp0_4.7.0-1ubuntu3_@.deb" {
      aarch64 = "cb0a0edb10e123432987cc57c7728dd3cb934d56d7050310ebccf904837c876d";
      x86_64 = "1da5239a2829ad5e91da02e8a56fd3cb8cff116e7adafeb07f9c9d6e7804f0f3";
    })
    (deb "libsubid4" "1:4.13+dfsg1-4ubuntu3" "pool/main/s/shadow/libsubid4_4.13+dfsg1-4ubuntu3_@.deb" {
      aarch64 = "e8a3a9442b755d75a6205bb0b5d4df108afb32b22efcb5bbae6ca33eb71e98e6";
      x86_64 = "1481997623efd28f9cfaed3f16041307545288d29d0ecf4bb90fb0c7d4f559bc";
    })
    (deb "netavark" "1.4.0-4" "pool/universe/n/netavark/netavark_1.4.0-4_@.deb" {
      aarch64 = "75d9e7919010769587372b751daa9ec60d32e3a0d263a4fdd2913f4bd1b9f2ba";
      x86_64 = "108681d08b9e81122adc95bc102a797bbd2d622c5071f4b51b6cfe67fa258be1";
    })
    (deb "passt" "0.0~git20240220.1e6f92b-1"
      "pool/universe/p/passt/passt_0.0~git20240220.1e6f92b-1_@.deb"
      {
        aarch64 = "5aadbb0812a14865eaf5c76e4babc058d9650f0258706b1d8f20560c43b9943c";
        x86_64 = "de07c44dcae84b58107cdf47e58f7d6ca2fdd466b193a10aea8a7115cf97bead";
      }
    )
    (deb "podman" "4.9.3+ds1-1build2" "pool/universe/libp/libpod/podman_4.9.3+ds1-1build2_@.deb" {
      aarch64 = "f2143f586831eded5109f063e88ecbaf4ead69c74841aa9f4d9521bc85db1fd0";
      x86_64 = "90c8b1120e60b6c8ea1ffcf473beb4de4602fff5e044b69f03adc4b3b63d969a";
    })
    (deb "runc" "1.1.12-0ubuntu3" "pool/main/r/runc-app/runc_1.1.12-0ubuntu3_@.deb" {
      aarch64 = "f7def51ad7f44711dfa63adef5cecf2745626efe02bd721b96c3f67018f74e55";
      x86_64 = "e99406d554277a7e812036bff7aa157e098b1e4f3169ea9985bec4e6b23a5b52";
    })
    (deb "slirp4netns" "1.2.1-1build2" "pool/universe/s/slirp4netns/slirp4netns_1.2.1-1build2_@.deb" {
      aarch64 = "c6d849427b983460007d2223788deeb46ce1afd6657307b00f39834db407ebac";
      x86_64 = "3fc72a72a376a3ad3b439434bc87d89d245f9d54a1d540e8a06b74d4e2385e0a";
    })
    (deb "uidmap" "1:4.13+dfsg1-4ubuntu3" "pool/main/s/shadow/uidmap_4.13+dfsg1-4ubuntu3_@.deb" {
      aarch64 = "737cf3f56c55e91c5da1b13c5d6241d5c5f252038855befb391fdb229514a857";
      x86_64 = "dc9a4a1b142812a951a2b2f68f774dc69acaabc85219caa2b04a750d75e01af9";
    })
  ];

  python = tmachineLib.workload "e2e-python";

  # One package-manager layer per environment, right after the distro's boot layers.
  packageLayer =
    ociRuntime:
    tmachineLib.mkPackageLayer {
      name = "ubuntu-podman-${ociRuntime}";
      distro = "ubuntu";
      packages = debs.${ociRuntime};
    };

  # OpenShell's Podman layer for the mode (the socket, the subordinate IDs and the test
  # environment), which holds nothing specific to Fedora, is the last of its base's layers.
  podmanLayer = mode: lib.last bases."fedora-podman-${mode}".layers;

  mkBase =
    {
      rootless,
      ociRuntime,
    }:
    {
      inherit (bases.ubuntu) machine;
      runtime = "podman";
      inherit rootless;
      images = [ python ];
      layers = bases.ubuntu.layers ++ [
        (packageLayer ociRuntime)
        (podmanLayer (if rootless then "rootless" else "rootful"))
      ];
    };

  debs = {
    crun = crunDebs;
    runc = runcDebs;
  };
in
{
  bases = lib.genAttrs [ "crun" "runc" ] (ociRuntime: {
    rootful = mkBase {
      rootless = false;
      inherit ociRuntime;
    };
    rootless = mkBase {
      rootless = true;
      inherit ociRuntime;
    };
  });

  features = {
    # The package enables the system socket and the users' socket, and an environment has one: the
    # one its base's layer enables. Mask the other.
    rootful = {
      name = "ubuntu-podman-rootful";
      podman = {
        symlinks = [
          {
            path = "etc/systemd/user/podman.socket";
            target = "/dev/null";
          }
        ];
        # Rootful containers run under Ubuntu's containers-default AppArmor profile, which denies
        # the ptrace and signal operations the sandbox supervisor needs, so a sandbox never becomes
        # healthy. Rootless containers are not confined by it. openshell-podman adds those
        # operations; AppArmor loads it from /etc/apparmor.d at boot.
        files = [
          {
            path = "etc/apparmor.d/openshell-podman";
            src = "${./features/ubuntu-podman/openshell-podman.apparmor}";
            mode = "0644";
          }
        ];
        driverSettings.app_armor_profile = "Localhost/openshell-podman";
      };
    };
    rootless = {
      name = "ubuntu-podman-rootless";
      podman = {
        symlinks = [
          {
            path = "etc/systemd/system/podman.socket";
            target = "/dev/null";
          }
        ];
        # Rootless Podman maps container IDs into tmachine's subordinate ranges.
        files = [
          {
            path = "etc/subuid";
            content = "tmachine:524288:65536\n";
          }
          {
            path = "etc/subgid";
            content = "tmachine:524288:65536\n";
          }
        ];
      };
    };
  };
}
