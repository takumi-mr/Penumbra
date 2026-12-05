# TinyEMU（RISC-V、MIT）をエミュレータ ABI v2 の Wasm モジュールとしてビルドする（ADR-0091 / ADR-0102）。
# ソースとデモ用のゲストイメージは取り込まず、ハッシュを固定して取得する。
{ pkgs }:
let
  src = pkgs.fetchurl {
    url = "https://bellard.org/tinyemu/tinyemu-2019-12-21.tar.gz";
    sha256 = "be8351f2121819b3172fcedce5cb1826fa12c87da1b7ed98f269d3e802a05555";
  };

  # Bellard が配布するデモ用のゲスト（bbl・Linux 4.15・BusyBox）。中身は GPL などで、再配布しない
  guest = pkgs.fetchurl {
    url = "https://bellard.org/tinyemu/diskimage-linux-riscv-2018-09-23.tar.gz";
    sha256 = "808ecc1b32efdd76103172129b77b46002a616dff2270664207c291e4fde9e14";
  };

  emulator = pkgs.pkgsCross.wasi32.stdenv.mkDerivation {
    pname = "penumbra-emulator-tinyemu";
    version = "2019-12-21";
    inherit src;
    nativeBuildInputs = [ pkgs.wasm-tools ];
    # wasm では使えない・意味のないホスト向けの堅牢化を外す
    hardeningDisable = [ "all" ];

    postPatch = ''
      # ゲストの電源オフは、プロセスを終了せずにフロントエンドへ知らせる。ゲストはスライスの
      # 終わりまで電源オフを要求し続けるので、TinyEMU 側の表示は消す
      sed -i '/printf("\\nPower off\.\\n");/d' riscv_machine.c
      substituteInPlace riscv_machine.c --replace-fail 'exit(0);' 'penumbra_poweroff();'
      # 64 ビットの CPU だけをビルドする（TinyEMU が emscripten 向けに持つ分岐を使う）
      sed -i '/with emscripten we compile a single CPU/{n;s/^#if defined(EMSCRIPTEN)$/#if 1/}' riscv_cpu.c
      grep -A1 'with emscripten we compile a single CPU' riscv_cpu.c | grep -qx '#if 1'
      # ゲスト ABI の通信路と時計コンソール（2・3 本目の virtio コンソール、ADR-0092 / ADR-0103）。
      # デバイスツリーを作る前に、ブロックデバイスの後へ追加する
      substituteInPlace riscv_machine.c --replace-fail '/* virtio filesystem */' \
        'PENUMBRA_ADD_CONSOLES(s, vbus, irq_num); /* virtio filesystem */'
      cat ${./cpu_hook.c} >> riscv_cpu.c
      cat ${./machine_hook.c} >> riscv_machine.c
      cp ${./penumbra_emu.c} penumbra_emu.c
      cp ${./penumbra_hooks.h} penumbra_hooks.h
      cp ${./penumbra_channel.c} penumbra_channel.c
      cp ${./penumbra_clock.c} penumbra_clock.c
    '';

    buildPhase = ''
      runHook preBuild
      $CC -O3 -flto -fno-strict-aliasing -D_GNU_SOURCE -DCONFIG_VERSION='"2019-12-21"' \
        -DMAX_XLEN=64 -DCONFIG_RISCV_MAX_XLEN=64 -include penumbra_hooks.h \
        -nostartfiles -Wl,--no-entry -Wl,-z,stack-size=1048576 -Wl,--strip-all \
        -o tinyemu.wasm \
        penumbra_emu.c penumbra_channel.c penumbra_clock.c riscv_cpu.c riscv_machine.c softfp.c virtio.c pci.c iomem.c cutils.c \
        simplefb.c
      runHook postBuild
    '';

    # エミュレータ ABI の外の import が残っていたら、ホストが読み込みを拒否する。ここで失敗させる
    doCheck = true;
    checkPhase = ''
      runHook preCheck
      wasm-tools print tinyemu.wasm | grep -E '^\s*\(import ' > imports.txt
      cat imports.txt
      if grep -v '(import "penumbra_emu_v2" ' imports.txt; then
        echo "imports outside the emulator ABI"
        exit 1
      fi
      runHook postCheck
    '';

    installPhase = ''
      runHook preInstall
      install -Dm644 tinyemu.wasm "$out/tinyemu.wasm"
      install -Dm644 MIT-LICENSE.txt "$out/MIT-LICENSE.txt"
      runHook postInstall
    '';

    meta.license = pkgs.lib.licenses.mit;
  };

  # 起動してシェルでいくつかのコマンドを実行し、電源を切るデモイメージ。
  # この BusyBox の init は引数なしの poweroff では電源を切らないため -f を付ける
  demo = pkgs.runCommand "penumbra-tinyemu-demo" { nativeBuildInputs = [ pkgs.python3 ]; } ''
    tar -xzf ${guest}
    cd diskimage-linux-riscv-*
    cat > input <<'INPUT'
    uname -a
    i=0; while [ $i -lt 2000 ]; do i=$((i+1)); done; echo loop-done-$i
    sleep 30; echo slept-$((6*7))
    seq 1 20000 > /big; a=$(md5sum < /big); sync; echo 3 > /proc/sys/vm/drop_caches
    [ "$(md5sum < /big)" = "$a" ] && echo disk-kept-$((6*7))
    poweroff -f
    INPUT
    mkdir -p "$out"
    # 出力ディレクトリがそのままイメージ置き場になる（ADR-0102）
    install -Dm644 -t "$out" bbl64.bin kernel-riscv64.bin root-riscv64.bin
    python3 -I ${./manifest.py} --rootfs root-riscv64.bin --input input --output "$out/linux.json"
    cp ${emulator}/tinyemu.wasm "$out/tinyemu.wasm"
  '';
in
{
  inherit emulator demo;
}
