{
  description = "Penumbra: headless PID 1 image (minimal Linux kernel + initramfs), its QEMU boot check (ADR-0046) and the TinyEMU emulator module (ADR-0091)";

  # nixos-26.11（2026-11-16 のコミット。採用時点で 2 週間以上前のものに固定）
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/d4dbb3b96579f83a33bfc323eaee0b6ec048adcd";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;
      linux = pkgs.linux_6_12;

      # ── penumbrad：musl の静的バイナリ（ヘッドレス、shell feature なし） ──
      penumbrad = pkgs.pkgsStatic.rustPlatform.buildRustPackage {
        pname = "penumbrad";
        version = (lib.importTOML ./Cargo.toml).workspace.package.version;
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            ./Cargo.toml
            ./Cargo.lock
            ./crates
            ./bins
          ];
        };
        cargoLock.lockFile = ./Cargo.lock;
        cargoBuildFlags = [
          "-p"
          "penumbrad"
          "--no-default-features"
        ];
        doCheck = false;
        meta.mainProgram = "penumbrad";
      };

      # ── 最小カーネル：tinyconfig ＋ os/kernel/penumbra.config ──
      kernel = pkgs.stdenv.mkDerivation {
        pname = "penumbra-kernel";
        inherit (linux) version src;
        nativeBuildInputs = with pkgs; [
          bc
          bison
          flex
          perl
          elfutils
          openssl
        ];
        fragment = ./os/kernel/penumbra.config;
        postPatch = "patchShebangs scripts";
        configurePhase = ''
          runHook preConfigure
          make tinyconfig
          ./scripts/kconfig/merge_config.sh -m .config "$fragment"
          make olddefconfig
          # 断片で有効にした設定が依存関係で落ちていないか確かめる
          missing=0
          while IFS= read -r line; do
            case "$line" in
              CONFIG_*=*)
                if ! grep -qxF "$line" .config; then
                  echo "kernel config dropped: $line"
                  missing=1
                fi
                ;;
            esac
          done < "$fragment"
          [ "$missing" -eq 0 ]
          runHook postConfigure
        '';
        buildPhase = ''
          runHook preBuild
          make -j"$NIX_BUILD_CORES" bzImage
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          install -Dm644 arch/x86/boot/bzImage "$out/bzImage"
          install -Dm644 .config "$out/config"
          runHook postInstall
        '';
      };

      # ── vfkit（macOS の microVM 層）のゲストカーネル（ADR-0099） ──
      # 標準の x86_64 設定に virtio のコンソールと vsock を足した bzImage。
      guestKernel = pkgs.stdenv.mkDerivation {
        pname = "penumbra-guest-kernel";
        inherit (pkgs.linux_6_1) version src;
        nativeBuildInputs = with pkgs; [
          bc
          bison
          flex
          perl
          elfutils
          openssl
          cpio
        ];
        fragment = ./os/kernel/guest-vfkit.config;
        postPatch = "patchShebangs scripts";
        configurePhase = ''
          runHook preConfigure
          make x86_64_defconfig
          ./scripts/kconfig/merge_config.sh -m .config "$fragment"
          make olddefconfig
          missing=0
          while IFS= read -r line; do
            case "$line" in
              CONFIG_*=*)
                if ! grep -qxF "$line" .config; then
                  echo "kernel config dropped: $line"
                  missing=1
                fi
                ;;
            esac
          done < "$fragment"
          [ "$missing" -eq 0 ]
          runHook postConfigure
        '';
        buildPhase = ''
          runHook preBuild
          make -j"$NIX_BUILD_CORES" bzImage
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          install -Dm644 arch/x86/boot/bzImage "$out/bzImage"
          install -Dm644 .config "$out/config"
          runHook postInstall
        '';
        dontFixup = true;
      };

      # ── initramfs：/init = penumbrad。デバイスノードは gen_init_cpio で root 不要に作る ──
      initramfs = pkgs.runCommandCC "penumbra-initramfs" { } ''
        tar -xJf ${linux.src} --wildcards '*/usr/gen_init_cpio.c' --strip-components=2
        $CC -O2 -o gen_init_cpio gen_init_cpio.c
        cat > spec <<SPEC
        dir /dev 0755 0 0
        nod /dev/console 0600 0 0 c 5 1
        nod /dev/null 0666 0 0 c 1 3
        dir /proc 0555 0 0
        dir /sys 0555 0 0
        dir /tmp 1777 0 0
        file /init ${lib.getExe penumbrad} 0755 0 0
        SPEC
        mkdir -p "$out"
        ./gen_init_cpio spec > "$out/initramfs.cpio"
      '';

      # ── エミュレータ層の TinyEMU とデモイメージ（ADR-0091） ──
      tinyemu = import ./emulators/tinyemu { inherit pkgs; };

      image = pkgs.linkFarm "penumbra-image" [
        {
          name = "bzImage";
          path = "${kernel}/bzImage";
        }
        {
          name = "initramfs.cpio";
          path = "${initramfs}/initramfs.cpio";
        }
        {
          name = "kernel.config";
          path = "${kernel}/config";
        }
      ];

      # PID 1 の引数はカーネルコマンドラインの `--` 以降で渡す
      kernelCmdline = "console=ttyS0 panic=-1 -- --lockdown=strict --dev-attestation";
      qemuArgs = [
        "-machine q35"
        "-cpu max"
        "-m 1024"
        "-smp 2"
        "-device virtio-rng-pci"
        "-kernel ${image}/bzImage"
        "-initrd ${image}/initramfs.cpio"
        "-no-reboot"
      ];

      # ── QEMU 起動検証：PID 1 が封鎖下でブートデモを完走し、電源を切ること ──
      bootCheck = pkgs.runCommand "penumbra-boot-check" { nativeBuildInputs = [ pkgs.qemu ]; } ''
        # サンドボックスに /dev/kvm がなければ TCG で動かす
        timeout 900 qemu-system-x86_64 -accel kvm -accel tcg ${lib.concatStringsSep " " qemuArgs} \
          -append "${kernelCmdline}" \
          -display none -monitor none -serial file:serial.log || true
        fail=0
        for marker in \
          "mode=strict" \
          "seccomp=Enforced" \
          "landlock_net=FullyEnforced" \
          "seccomp_allowlist=true" \
          "[7] Approval without a device signature is refused" \
          "[8] Async Effect" \
          "=== Penumbra Core Demo Finished Cleanly ===" \
          "penumbrad (PID 1): finished; powering off" \
          "reboot: Power down"
        do
          if ! grep -qF -- "$marker" serial.log; then
            echo "missing from the serial log: $marker"
            fail=1
          fi
        done
        if grep -qE "landlock=(NotEnforced|Unsupported)|Kernel panic" serial.log; then
          echo "unexpected: Landlock not enforced or kernel panic"
          fail=1
        fi
        if [ "$fail" -ne 0 ]; then
          echo "----- serial log -----"
          cat serial.log
          exit 1
        fi
        mkdir -p "$out"
        cp serial.log "$out/"
      '';

      # 対話的に起動する（シリアルコンソールに出力、終了すると QEMU も終わる）
      runQemu = pkgs.writeShellApplication {
        name = "penumbra-qemu";
        runtimeInputs = [ pkgs.qemu ];
        text = ''
          exec qemu-system-x86_64 -accel kvm -accel tcg ${lib.concatStringsSep " " qemuArgs} \
            -append "${kernelCmdline}" -nographic "$@"
        '';
      };
    in
    {
      packages.${system} = {
        inherit
          penumbrad
          kernel
          initramfs
          image
          ;
        default = image;
        guest-kernel = guestKernel;
        tinyemu = tinyemu.emulator;
        tinyemu-demo = tinyemu.demo;
      };
      apps.${system}.default = {
        type = "app";
        program = lib.getExe runQemu;
      };
      checks.${system}.boot = bootCheck;
      formatter.${system} = pkgs.nixfmt-rfc-style;
    };
}
