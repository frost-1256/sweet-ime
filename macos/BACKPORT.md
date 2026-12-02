# macOS 10.9 バックポート

Issue #27 `backport/macos-10.9` は `v0.5.4` (`fdb3d84885fc5d9352afe8dcf8927ac581f39648`) から始まり、現在は `v1.1.2` に追従している。
上流のリリースに追従するときは、そのリリースのタグをこのブランチにマージする（`git merge v<版>`）。
履歴を書き換えないように、リベースはしない。マージで競合しやすいのは `macos/main.m` と `macos/candidate_panel.m` で、
上流側の版を取り込んでから、10.9 にない API に `SWEET_MAVERICKS` の分岐を当て直す。
リリースの合間に取り込むのは、対象に影響するセキュリティ修正だけにする。修正コミットを確認し、
`git cherry-pick -x <commit>` で取り込む。依存する変更がある場合は修正に必要な差分を抽出し、元のコミットを記録する。
main へはマージしない。

## 対象と検証

- Mac Pro Mid 2010、OS X 10.9 Mavericks、GTX 680 を対象とし、まず x86_64 の InputMethodKit 本体と辞書で検証する。
- 設定アプリ（egui）は含めない。代わりに入力メニューの「設定…」と「Sweet IME について」から、本体の AppKit 製の設定ウィンドウ（`macos/settings_window.m`）を開く。変換と学習の主なオン・オフ、学習データの消去、バージョンとライセンスを扱い、`crates/macos/src/mavericks.rs` の関数で `~/Library/Application Support/SweetIME/config.txt` を読み書きする。それ以外の設定（キー割り当てなど）は、そのファイルを UTF-8 の `key = value` 形式で編集する。キーと値は `crates/engine/src/session/options.rs` を参照する。AI モデルは `zenz.swz` を同じフォルダーに置く。
- 初回起動と基本変換を辞書だけで検証し、その後 zenz を測る。AVX2 と FMA を利用できない x86 向けのスカラー分岐は既存の `crates/zenz/src/kernels.rs` にある。
- 標準 Rust の x86_64 macOS 対応下限は 10.12。現行の `macos/build.sh` は macOS 15 向けの配布ビルド。
- 最終成果物の Mach-O ロードコマンドと依存シンボルを `otool -l`、`otool -L`、`nm -u` で確認し、実機か同等の 10.9 環境で入力ソースの登録、再ログイン後の選択、ひらがな入力、候補表示、確定を確認する。

参考資料は [Rust の macOS 対応範囲](https://doc.rust-lang.org/rustc/platform-support/apple-darwin.html) と [Mavericks Porting Resources](https://github.com/wowfunhappy/mavericks-porting-resources)。

## 10.9 SDK でのリンク検証

PowerShell 7、Rust の `x86_64-apple-darwin` ターゲット、LLVM の `clang`・`ld64.lld`・`llvm-objdump`、展開済みの SDK を使う。Windows では SDK 内のシンボリックリンクを実体として展開する。フレームワーク内の入れ子のリンク（`CoreServices.framework/Frameworks/AE.framework/Headers` など）も解決されていることを確認する。

```powershell
./macos/build-mavericks.ps1 -HeadersSdk /path/to/MacOSX11.3.sdk -MavericksSdk /path/to/MacOSX10.9.sdk -LlvmBin /path/to/llvm/bin
```

Rust 1.100.0 の配布済み標準ライブラリを用い、旧 SDK にない乱数と時刻の呼び出しは `mavericks_compat.c` で補う。AppKit 側は新しい SDK のヘッダーで可用性を検査し、Mavericks 用に旧 API の経路を選んでコンパイルする。最終リンクは 10.9 SDK を使用する。出力は `target/mavericks/SweetIME`。

この手順で 10.9 を最低 OS とする本体のリンクまで確認した。Rust オブジェクトの最低 OS は 10.12 のままなので、リンクの成功だけでは Mavericks での起動や ABI の互換性は確認できない。実機テストが残っている。

## CI と公開

`backport/macos-10.9` への push で Actions の `Build Mavericks backport` が走る。同じ版の通常リリースの `SweetIME-macOS.zip` から辞書、アイコン、ライセンスを取り出して `SweetIME-Mavericks.zip` を組み立て、Intel の macOS で基本変換を確認する。成果物 `SweetIME-Mavericks-x86_64` には実行ファイルを含む tar.gz が入る。

`mavericks-v<版>`（例: `mavericks-v1.1.2`）の注釈付きタグを push すると、そのタグでプレリリースを公開する。タグの版はワークスペースの版と一致させる。通常リリースより後に公開し、v0.5.4 のプレビューで使った `backport/macos-10.9` タグは動かさない。
