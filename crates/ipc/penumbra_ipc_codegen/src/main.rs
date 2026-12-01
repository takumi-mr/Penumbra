//! `penumbra_ipc` の Cap'n Proto バインディングを再生成する開発ツール（ADR-0054）。
//!
//! `crates/ipc/penumbra_ipc/schema/ipc.capnp` から `src/ipc_capnp.rs` を作る。
//! `capnp` コンパイラが必要（`task ipc-codegen` はフレークの nixpkgs から取る）。
//! 生成物はリポジトリに置くため、通常のビルドにはこのツールも `capnp` も要らない。
//! 出力は整形しない（rustfmt の版の違いで差分が出ないように）。`lib.rs` で `#[rustfmt::skip]` する。
//! CI は再生成して差分がないことを確かめる。

use std::error::Error;
use std::path::Path;

fn main() -> Result<(), Box<dyn Error>> {
    let ipc = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("the codegen crate lives under crates/ipc")?
        .join("penumbra_ipc");
    let schema_dir = ipc.join("schema");
    let out_dir = ipc.join("src");

    capnpc::CompilerCommand::new()
        .src_prefix(&schema_dir)
        .file(schema_dir.join("ipc.capnp"))
        .output_path(&out_dir)
        .run()?;
    println!("regenerated {}", out_dir.join("ipc_capnp.rs").display());
    Ok(())
}
