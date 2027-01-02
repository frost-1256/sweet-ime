# Sweet IME への貢献

バグ報告、変換例の提供、ドキュメントの改善、コードの変更を歓迎します。

このプロジェクトに参加するすべての人は、[行動規範](CODE_OF_CONDUCT.md)に従ってください。

## Issue を作る

[Issue 一覧](https://github.com/frost-1256/sweet-ime/issues)で同じ報告がないか確認し、[内容に合うテンプレート](https://github.com/frost-1256/sweet-ime/issues/new/choose)を選んでください。

- **動作の不具合** は、Sweet IME と OS のバージョン、入力先アプリ、再現手順、実際の動作と期待する動作を書いてください。
- **変換結果や候補順の問題** は、入力した読み、実際の候補、期待する候補を書いてください。直前の文脈や AI 変換の有無が影響する場合は、それも添えてください。
- **機能の提案** は、困っている場面と、どう使えると助かるかを書いてください。

Issue を作るときは、次のルールを守ってください。

- 1 つの Issue には 1 つの問題だけを書いてください。別の問題を既存の Issue のコメントに追記せず、新しい Issue を作ってください。
- Issue は必ずテンプレートから作成してください。テンプレートに合わない Issue は閉じることがあります。
- 設定アプリの「GitHub に送る」は、変換結果の報告だけに使ってください。表示や操作の不具合は「バグ報告」、改善の提案は「機能要望」のテンプレートから送ってください。

再現例、ログ、スクリーンショットに個人情報や入力履歴が含まれる場合は、公開できる内容に置き換えてください。

## コードを変更する

Sweet IME は GitHub Flow を使います。変更ごとに最新の `main` から作業ブランチを作り、`main` に PR を送ってください。

1. リポジトリをフォークし、元のリポジトリの最新の `main` を起点に作業ブランチを作ります。
2. 変更は目的ごとにまとめます。共通の変換処理は `crates/engine`、OS 固有の処理は各プラットフォームの実装に置きます。
3. Rust の変更箇所は `rustfmt` で整形します。短いコミットメッセージで変更内容を表してください。
4. 変更した箇所の動作を確認し、作業ブランチをプッシュして `main` への PR を作ります。マージ後は作業ブランチを削除できます。

Windows、Linux（fcitx5 / IBus）、macOS、Android のビルド手順は下の [ソースからビルドする](#ソースからビルドする) を参照してください。生成した辞書、モデル、ビルド成果物は Git に追加しないでください。

### AI ツールを使う場合

AI ツールは利用できます。PR を送る前に、変更内容を自分で読み、動作を確認してください。外部のコード、画像、その他の素材を取り込む場合は、出典とライセンスを確認し、今回の使い方が許可されていることを確かめてください。必要な著作権表示やライセンス文は残してください。AI が提案した素材の出典や利用条件を確認できない場合は、PR に含めないでください。

## ソースからビルドする

### 必要なもの
- Stable Rust（Edition 2024）
- `third_party/mozc-data` に Mozc OSS 辞書（リビジョンは `.github/workflows/windows.yml` に固定）

### Windows
```powershell
rustup target add i686-pc-windows-msvc
powershell -ExecutionPolicy Bypass -File scripts\build.ps1
```
`dist\` とインストーラー `out\SweetIME-Setup.exe` を生成します。辞書のみ作成する場合は `./scripts/build-dictionary.ps1 -Output data/system.dict` を実行します。

### Linux
```sh
# Nix ビルド + D-Bus テストハーネス
nix build
nix develop .#fcitx5-test --command sh crates/fcitx5/tests/run-dbus-harness.sh result
nix develop .#ibus-test --command sh crates/ibus/tests/run-ibus-harness.sh result

# 両フロントエンドを含むアーカイブの生成（fcitx5 と IBus の開発ライブラリが必要）
bash scripts/package-linux.sh x86_64 out/SweetIME-Linux-x86_64.tar.gz
```

CMake での手動ビルド（Rust・CMake・`libfcitx5core-dev` が必要。fcitx5 アドオンと `system.dict` のみを導入します）:
```sh
git clone --filter=blob:none --no-checkout https://github.com/google/mozc third_party/mozc-data
git -C third_party/mozc-data sparse-checkout set src/data/dictionary_oss
git -C third_party/mozc-data checkout 1527a4cd1217cec4611cd4bc8d46f8c66ea79e6a
cmake -S crates/fcitx5 -B build -DCMAKE_INSTALL_PREFIX=/usr
cmake --build build && sudo cmake --install build
cargo build --release -p sweet-dictc
target/release/sweet-dictc third_party/mozc-data/src/data/dictionary_oss system.dict
sudo install -Dm644 system.dict /usr/share/sweet-ime/system.dict
```

### macOS
```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
pwsh -File scripts/build-dictionary.ps1 -Output data/system.dict
bash macos/build.sh
```

### Android
```powershell
# Windows
powershell -ExecutionPolicy Bypass -File android/build.ps1 -Install

# Linux（PowerShell 7 の pwsh が必要です。bash では動きません）
pwsh android/build.ps1 -Install
```
`ANDROID_HOME` を指定しないときは、Windows では `%LOCALAPPDATA%\Android\Sdk`、Linux では `~/Android/Sdk` を使います。
Android SDK（`platforms;android-36`, `build-tools;36.0.0`, NDK）、JDK 17+、`cargo-ndk`、`aarch64-linux-android` / `x86_64-linux-android` ターゲットが必要です。

## テストする

ワークスペースのテストは直列で実行します。

```sh
cargo test --locked --workspace --all-targets -- --test-threads=1
```

`data/system.dict` がないと、一部の変換テストがスキップされます。変換処理を変更した場合は、先に辞書を用意してから実行してください。
- **Windows TSF ハーネス**: `cargo run --locked --release -p sweet-tsf --example harness`
- **精度・速度評価**: `sweet-cli data/system.dict eval <evaluation.tsv>`（`SWEET_ZENZ` 指定で AI 変換込み評価）

## PR を作る

変更の理由、利用者から見た違い、影響するプラットフォーム、確認した内容を書いてください。関連する Issue があればリンクし、表示を変更した場合はスクリーンショット、性能を変更した場合は計測条件と結果を添えてください。実行できなかった確認も書いておくと、レビュー時に残りの確認が分かります。

`main` へのマージには、必須の GitHub Actions チェックと、最新コミットに対する Pullfrog の `pullfrog-approval` チェックが必要です。レビューの概要とインラインの指摘を確認し、修正するか対応しない理由を返信してください。
