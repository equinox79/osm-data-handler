# osm-data-handler

Geofabrik の OSM PBF ファイル（`.osm.pbf`）から、**国 (`country`)・都道府県/州 (`prefecture`)・市区町村/郡 (`municipality`)** の 3 階層行政界ポリゴンを抽出・統合・共有境界保持簡略化・検証・パック出力するための Rust 製 CLI ツールです。

オフライン逆ジオコーダ（`mgc-micro-geocoder` / `mgc.bin` 形式など）向けのデータ生成から、ブラウザ上でのポリゴン検証まで一貫して行えます。

![全アジア 3 階層行政界ポリゴン](docs/images/asia-coverage.png)

## 主な機能

- **Geofabrik ダウンロード支援 (`geofabrik` / `gf`)**: サーバー負荷に配慮した単一ストリーム順次 DL（待機秒数・レジューム・MD5 自動検証・`_downloads.json` 記録・更新チェック）。
- **高速 3 パス並列 PBF 抽出 (`extract` / `batch`)**: 全アジア 45 カ国＋ロシア極東＋全オセアニア 25 カ国・地域＋全欧州 49 カ国・地域の **120 プロファイル** に対応。`gcc-states`・`malaysia-singapore-brunei`・`american-oceania`・`guernsey-jersey` などの複数国・地域パックも自動展開。
- **共有境界保持・階層別ポリゴン簡略化 (`sim`)**: 隣接ポリゴン間の隙間や重なりを出さない Douglas-Peucker 簡略化（量子化 `1e-4 deg ≈ 11.1m`）とサイズシミュレーション。
- **中立 `mgc` 入力スキーマ v1 エクスポート (`pack`)**: 1 ファイル 1 階層・フル解像度（`source_tolerance_m = 0.0`）・`names`/`parents`/`source_id`/`flags` 付き GeoJSON と `manifest.json` を出力（`--compare` で事前サイズ試算も可）。
- **内蔵ブラウザ検証ビューア (`serve`)**: 3 階層表示切替、クリック／座標逆ジオコーディング、日英名検索、生頂点表示、リアルタイム簡略化シミュレータ＋地図重畳比較。

### 処理パイプライン

```mermaid
flowchart LR
    GF["Geofabrik PBF<br/>(gf download)"] --> EXT["3パス並列抽出<br/>(extract / batch)"]
    EXT --> RAW["国別 3階層 GeoJSON<br/>(output/raw/)"]
    RAW --> PACK["中立スキーマ v1 出力<br/>(pack --schema mgc-v1)"]
    RAW --> SIM["共有境界保持 簡略化<br/>(sim / batch --merge-simplified)"]
    PACK --> MGC["mgc-build<br/>(mgc.bin 生成)"]
    SIM --> VIEW["ブラウザ検証ビューア<br/>(serve :8787)"]
    PACK --> VER["データ品質・代表点検証<br/>(verify)"]
```

### 出力例（日本：政令指定都市の行政区分割）

政令指定都市 20 市を行政区（`admin_level=8`, 171 区、2024 年再編後の浜松市 3 区を含む）単位で抽出し、共有境界を保ったまま簡略化した例です。

![日本 3 階層ポリゴン（関東・東海・近畿 拡大）](docs/images/japan-kanto-tokai.png)

---

## 動作環境・インストール・ビルド

- **Rust**: 1.75 以上（Windows / Linux / macOS 対応、純 Rust 構成のため C ライブラリ依存なし）
- **`curl`**: `geofabrik` サブコマンドのダウンロード・更新チェックに使用（Windows では `curl.exe`、Linux / macOS では `curl` を自動選択）

### WSL / Linux でのインストール

純 Rust 構成（C ライブラリ依存なし・ビューア HTML も単一バイナリへ埋め込み済み）のため、前提パッケージと Rust を入れた上で `cargo install` するだけで `~/.cargo/bin/osm-data-handler` へ導入できます。

```bash
# 1. 前提パッケージ（Ubuntu / Debian 系・WSL 既定の場合）
sudo apt update && sudo apt install -y build-essential curl git

# 2. Rust 未導入の場合（Rust 1.75 以上）
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 3-A. GitHub から直接インストール（おすすめ）
cargo install --git https://github.com/equinox79/osm-data-handler.git
# ※ Private リポジトリ（SSH 鍵設定済み）の場合:
# cargo install --git ssh://git@github.com/equinox79/osm-data-handler.git

# 3-B. 手元に clone してインストールする場合
git clone https://github.com/equinox79/osm-data-handler.git
cd osm-data-handler
cargo install --path .

# 4. 動作確認
osm-data-handler --help
```

#### WSL / Linux 利用時の Tips

- **アップデート（最新版へ更新）**: `cargo install --git https://github.com/equinox79/osm-data-handler.git --force`（または `git pull && cargo install --path . --force`）で上書き更新できます。
- **Windows 側の DL 済み PBF を共有する（二重 DL 回避）**: Windows 側に Geofabrik PBF を保存してある場合は、環境変数 `GEOFABRIK_DIR` に `/mnt/...` パスを設定すればそのまま参照できます（`~/.bashrc` や `~/.zshrc` に追記すると毎回指定不要です）。
  ```bash
  export GEOFABRIK_DIR="/mnt/d/data/geofabrik"
  osm-data-handler gf list asia
  ```
- **WSL2 での処理速度を上げるコツ**: `/mnt/c` や `/mnt/d` 経由のファイル書き込みは WSL2 の仕様上遅くなりやすいため、ソースの clone 先や `--out-dir`（`output/raw` や `output/mgc-v1`）は **WSL 側のホーム配下（例: `~/work/osm-output`）** に置くと抽出・パック生成が大幅に高速になります。
- **WSL2 から Windows ブラウザで検証ビューアを開く**: WSL2 内で `osm-data-handler serve <file.geojson> --port 8787` を起動すれば、WSL2 の自動ポート転送により Windows 側ブラウザからそのまま `http://127.0.0.1:8787/` で閲覧できます。
- **PATH が通っていない場合**: `osm-data-handler: command not found` が出るときは `~/.bashrc`（または `~/.zshrc`）に `export PATH="$HOME/.cargo/bin:$PATH"` を追記して再読み込みしてください。

### ローカルビルド・テスト（Windows / Linux / macOS 共通）

```powershell
cargo build --release
cargo test
```

実行ファイルは `target\release\osm-data-handler.exe`（Linux / macOS では `target/release/osm-data-handler`）に生成されます。

---

## クイックスタート（全アジア一括ワークフロー）

```powershell
# 任意: Geofabrik PBF の保存先を環境変数で指定（未指定時はカレント配下の .\geofabrik）
# $env:GEOFABRIK_DIR = "D:\data\geofabrik"

# 1. Geofabrik から PBF をダウンロード
.\target\release\osm-data-handler.exe gf list asia
.\target\release\osm-data-handler.exe gf download japan south-korea taiwan

# 2. DL 済み全 PBF を一括抽出 → 統合 → 階層別簡略化（国 200m / 都道府県 100m / 市区町村 50m）
.\target\release\osm-data-handler.exe batch `
  --out-dir output\raw `
  --merge-simplified output\asia-all-200-100-50m.geojson `
  --country-tol 200 --prefecture-tol 100 --municipality-tol 50

# 3. 既知 38 都市での逆ジオコーディング検証
.\target\release\osm-data-handler.exe verify output\asia-all-200-100-50m.geojson

# 4. ブラウザ検証ビューア起動
.\target\release\osm-data-handler.exe serve output\asia-all-200-100-50m.geojson --port 8787

# 5. アプリ組込用の地域分割パック＋Admin1 コアパック＋manifest.json を生成
.\target\release\osm-data-handler.exe pack --raw-dir output\raw --out-dir output\packs --lang ja
```

---

## コマンドリファレンス

### 1. Geofabrik ダウンロード支援 (`geofabrik` / 短縮名 `gf`)

既定の保存先ルートは `geofabrik`（`--dir` または環境変数 `GEOFABRIK_DIR` で変更可能）で、`https://download.geofabrik.de/` と同一の階層（例: `asia\japan\japan-261209.osm.pbf`）で保存されます。DL 履歴は `_downloads.json` に自動記録されます。

```powershell
# DL 済 / 未 DL の一覧表示
.\target\release\osm-data-handler.exe gf list                  # 世界の国・主要地域一覧
.\target\release\osm-data-handler.exe gf list --continents     # 大陸一覧と配下の DL 進捗 (例: 38/39)
.\target\release\osm-data-handler.exe gf list asia             # アジア配下の全地域
.\target\release\osm-data-handler.exe gf list -d               # DL 済みのみ
.\target\release\osm-data-handler.exe gf list asia -m          # アジアの未 DL のみ
.\target\release\osm-data-handler.exe gf list --json           # JSON 出力

# 大陸一覧 / キーワード・ISO コード検索
.\target\release\osm-data-handler.exe gf search
.\target\release\osm-data-handler.exe gf search asia --children
.\target\release\osm-data-handler.exe gf search JP

# ダウンロード（ID / パス / ISO3166-1 / ISO3166-2 / 英語名で複数指定可）
.\target\release\osm-data-handler.exe gf download japan KR TW --dry-run
.\target\release\osm-data-handler.exe gf download afghanistan --delay-secs 5

# ローカル保存済み PBF の一覧と Geofabrik 最新版との更新チェック
.\target\release\osm-data-handler.exe gf status
.\target\release\osm-data-handler.exe gf status --check-updates
```

主なダウンロードオプション:
- `--dry-run`: 実際のダウンロードを行わず、解決先 URL・サイズ・保存先のみ確認
- `--delay-secs <N>`: 連続ダウンロード時のファイル間待機秒数（既定: `5` 秒）
- `--limit-rate <RATE>`: 帯域制限（例: `2M`, `500K`）
- `--as-latest`: 日付ファイル名ではなく `*-latest.osm.pbf` として保存
- `--force`: 同サイズファイルが既存でも再ダウンロード
- `--no-verify`: ダウンロード後の MD5 検証をスキップ
- `--refresh-index`: キャッシュ済みインデックス（`_index-v1-nogeom.json`、24 時間有効）を強制再取得

---

### 2. 行政界の調査・抽出・統合・検証 (`inspect` / `extract` / `batch` / `merge` / `verify`)

```powershell
# PBF 内の admin_level 構成とサンプルリレーションを確認
.\target\release\osm-data-handler.exe inspect geofabrik\asia\japan\japan-261209.osm.pbf

# 単一 PBF から 3 階層ポリゴンを抽出（プロファイルはパスから自動判定、--country で明示も可）
.\target\release\osm-data-handler.exe extract geofabrik\asia\japan\japan-261209.osm.pbf -o output\japan-admin-3levels.geojson
.\target\release\osm-data-handler.exe extract geofabrik\asia\gcc-states\gcc-states-261209.osm.pbf -o output\sa.geojson --country SA

# 複数 GeoJSON を 1 ファイルに結合（(level, osm_id) で重複除去）
.\target\release\osm-data-handler.exe merge output\raw\jp-admin-3levels.geojson output\raw\kr-admin-3levels.geojson -o output\jp-kr.geojson

# 抽出結果の妥当性確認（全アジア 38 都市＋オセアニア 13 都市での逆ジオコーディング＋品質検査）
.\target\release\osm-data-handler.exe verify output\asia-all-200-100-50m.geojson
```

`extract` の主なオプション:
- `--country <CODE>`: 国/地域プロファイル（例: `JP`, `CN`, `KR`, `TW`, `PH`, `TH`, `VN`, `ID`, `IN`, `SA`, `AE`, `RU-FE`, `AU`, `NZ`, `PG`, `FJ`, `GU`, `NC`, `PF` 等 71 プロファイル）
- `--admin1-levels` / `--admin2-levels`: OSM の `admin_level` をカンマ区切りで手動上書き（例: `--admin2-levels 7,8`）
- `--ward-mode <wards|cities|both>`（日本向け、既定: `wards`）
  - `wards`: 政令指定都市（20 市）を行政区（`admin_level=8`、171 区）単位で出力
  - `cities`: 政令指定都市を市全体（`admin_level=7`）で出力
  - `both`: 市全体と行政区の両方を出力
- `--include-unaffiliated`: 日本の `所属未定地` を含める（既定では除外）

---

### 3. ポリゴン簡略化シミュレーション (`sim`)

共有境界を壊さないトポロジ保持 Douglas-Peucker で、複数許容誤差ごとの頂点数・GeoJSON・gzip・`mgc.bin` ポリゴン本体（`s_pidx + s_pdata`）のサイズを比較できます。

```powershell
# 複数許容誤差の一括比較（階層別内訳つき）
.\target\release\osm-data-handler.exe sim output\japan-admin-3levels.geojson --by-level

# 階層別許容誤差（国 200m / 都道府県 100m / 市区町村 50m）で簡略化 GeoJSON を書き出し
.\target\release\osm-data-handler.exe sim output\japan-admin-3levels.geojson `
  --country-tol 200 --prefecture-tol 100 --municipality-tol 50 `
  --export output\japan-admin-3levels-200-100-50m.geojson
```

---

### 4. 中立 `mgc` 入力スキーマ v1 エクスポート (`pack`)

`mgc-build` 側との責任分界（取得・OSM 解釈・完成形名組立・フル解像度出力＝本ツール、簡略化・量子化・グリッド・`mgc.bin` ビルド＝`mgc-build`）に基づき、**1 ファイル 1 階層・フル解像度 (`source_tolerance_m = 0.0`, `1e-7` 度頂点一致)・`mgc` メタデータヘッダ付き**の GeoJSON パックと `manifest.json` を出力します。

```powershell
# 中立スキーマ v1（フル解像度、既定）で全パック＋manifest.json を出力
.\target\release\osm-data-handler.exe pack --raw-dir output\raw --out-dir output\mgc-v1

# 特定パックのみ出力（例: 日本 Admin2 とアジア Admin1 コア）
.\target\release\osm-data-handler.exe pack --raw-dir output\raw --out-dir output\mgc-v1 --packs jp,asia-admin1

# 純粋スキーマ v1 のみ（N03_* 互換フィールドを省く）
.\target\release\osm-data-handler.exe pack --raw-dir output\raw --out-dir output\mgc-v1 --mgc-compat false

# （事前検討・参考用）mgc.bin 推定サイズベンチマーク（正式ビルド・統計は mgc-build を正とします）
.\target\release\osm-data-handler.exe pack --raw-dir output\raw --compare --lang ja
```

主なオプション:
- `--schema <mgc-v1|legacy>`（既定: `mgc-v1`）: 中立入力スキーマ v1（フル解像度既定）または旧形式
- `--packs <all|asia|oceania|europe|id,...>`: 対象パック（`jp`, `asia-*`, `ru-fe`, `oceania-*`, `europe-west`, `europe-south`, `europe-north`, `europe-east`, `europe-admin1`, `europe-country`）
- `--allow-partial`: 未抽出のプロファイルをスキップして、抽出済みの国だけでパックを組み立てる（段階的な地域追加向け）
- `--geofabrik-dir <DIR>`: `_downloads.json` から入力 PBF のスナップショット日付・MD5 を自動記録（`GEOFABRIK_DIR` 対応）
- `--mgc-compat <true|false>`（既定: `true`）: 移行期間中の互換用として `N03_007` / `N03_001` / `N03_004` を併記
- `--tol <m>`: 既定 `0`（フル解像度）。正の値を明示したときのみ簡略化し、`mgc.source_tolerance_m` に記録
- `--lang <ja|en|native>`（既定: `ja`）: `N03_*` 互換ラベルおよび `--schema legacy` / `--compare` 時の表示言語

*(注: `--compare` および `sim` の `mgc.bin` サイズ試算は事前検討用の推定値であり、最終的な簡略化・`border_m`・バイナリ生成の正は `mgc-build` です)*

---

### 5. ブラウザ検証ビューア (`serve`)

```powershell
.\target\release\osm-data-handler.exe serve output\asia-all-200-100-50m.geojson --port 8787
```

起動後、ブラウザで `http://127.0.0.1:8787/` を開きます。
- 3 階層（国 / 都道府県 / 市区町村）の表示切替、地理院地図 / OSM ベースマップ切替
- 地図クリックまたは緯度経度入力による高速逆ジオコーディング（`/api/lookup`、約 0.1〜0.3ms）
- 日本語名・英語名・OSM ID・コードによるインクリメンタル検索
- 選択フィーチャの生頂点ドット・外周／穴の強調表示
- 画面内からのリアルタイム簡略化シミュレータ＆地図重畳比較（`/api/sim`, `/api/sim-features`）

---

## 出力 GeoJSON のプロパティ

1 行 1 Feature 形式の標準 GeoJSON (`FeatureCollection`) で出力されます。

### 基本プロパティ (`extract` / `batch` / `merge` / `sim`)

| プロパティ | 内容 | 例 |
|---|---|---|
| `level` | 階層区分 | `"country"` / `"prefecture"` / `"municipality"` |
| `admin_level` | OSM の `admin_level` | `2` / `3` / `4` / `5` / `6` / `7` / `8` |
| `osm_id` | OSM リレーション ID | `382313`, `1543125`, `413415` |
| `name` | OSM 現地語名（日本の政令市の区は「市名＋区名」） | `"日本"`, `"北海道"`, `"札幌市中央区"`, `"เขตคลองสาน"` |
| `name_en` | 英語名 (`name:en`) | `"Japan"`, `"Chuo Ward"`, `"Khlong San District"` |
| `name_ja` | 日本語名 (`name:ja`) | `"日本"`, `"タイ王国"`, `"バンコク"` |
| `country` | 所属国名（現地語） | `"日本"`, `"ประเทศไทย"` |
| `prefecture` | 所属都道府県/州名（現地語、国レベルは `null`） | `"北海道"`, `"กรุงเทพมหานคร"` |
| `city` | 中間市名（日本の政令市 `L8`、中国 `L5` 等） | `"札幌市"`, `"福州市"` |
| `ward` | 行政区名（日本の政令市 `L8` のみ） | `"中央区"` |
| `pref_code` | 都道府県コード（日本 2 桁、海外は `ISO3166-2` 等） | `"01"`〜`"47"`, `"TH-10"` |
| `jis_code` | 日本の 5 桁全国地方公共団体コード | `"01202"`（該当なしは `null`） |
| `iso3166_1` | ISO 3166-1 国コード | `"JP"`, `"TH"` |
| `iso3166_2` | ISO 3166-2 コード | `"JP-01"`, `"TH-10"` |
| `osm_ref` | OSM の生の `ref` タグ | `"012025"` |
| `wikidata` | Wikidata QID | `"Q1079635"` |
| `flags` | OSM タグから自動検出した属性フラグ（空時は省略） | `["maritime"]`, `["disputed"]` |

### 中立 `mgc` 入力スキーマ v1 (`pack --schema mgc-v1`)

ファイル先頭に外部メンバー `"mgc"`（`schema: 1`, `source`, `snapshot`, `license`, `attribution`, `level`, `source_tolerance_m`, `generator`）を付与し、1 ファイル 1 階層・フル解像度（既定）で出力します。

| プロパティ | 内容 | 例 |
|---|---|---|
| `code` | ファイル内・パック横断で一意な ID（日本は 5 桁 JIS 優先、その他は `{ISO}:{osm_id}`） | `"13101"`, `"JP:4134315"`, `"TH:3147280"` |
| `country` | ISO 3166-1 alpha-2 国コード | `"JP"`, `"TH"` |
| `level` | 階層（`mgc.level` と一致） | `"country"` / `"admin1"` / `"admin2"` |
| `admin1_code` | ISO 3166-2 コード（判明時） | `"JP-01"`, `"TH-10"` |
| `names` | 表示用完成形の多言語名（`local` 必須、`en`/`ja` は存在時のみ） | `{"local":"札幌市中央区","en":"Chuo Ward, Sapporo","ja":"札幌市中央区"}` |
| `parents` | 上位階層の多言語名（`country`, `admin1`） | `{"country":{"names":{...}},"admin1":{"names":{...}}}` |
| `source_id` | 取得元 ID 群 | `{"osm_relation":3147280,"wikidata":"Q1019456"}` |
| `native_level` | OSM の `admin_level` | `6`, `8` |
| `flags` | 補足フラグ（空時は省略） | `["maritime"]`, `["disputed"]` |
| `N03_007` / `N03_001` / `N03_004` | 現行 `mgc-build` 互換用（`--mgc-compat false` で省略可） | `"TH:3147280"`, `"タイ王国 / バンコク"`, `"Khlong San District"` |

---

## 仕様・注意点

- **周辺国・地域の除外**: 各 PBF 抽出時に `ISO3166-1` / `ISO3166-2`・`subarea`・空間包含判定を組み合わせ、国境付近に混入する隣国の行政界リレーションを自動除外します。
- **Geofabrik 境界クリップの自動修復**: 国境沿いで欠損した `way` により開いたリングが発生した場合、端点間ブリッジ（`bridge_open_chains`）で外周リングを修復し、配下の自治体が欠落するのを防ぎます。
- **単一階層 Admin1 の自動昇格**: 配下に Admin2 を持たない直轄市・島嶼州（例: 韓国・世宗特別自治市、クアラルンプール、ドバイ、カタール、バーレーン、アゼルバイジャン、モルディブ等）は `municipality` にも自動出力し、市区町村レイヤの白抜きを防ぎます。
- **日本の政令指定都市**: `subarea` リレーションを優先し、未設定の行政区（例: 2024 年再編後の浜松市 3 区）は空間包含判定で自動補完します。行政区以外の `admin_level=8`（南鳥島・井之頭など）は除外されます。
- **領海・水域について**: OSM の行政界ポリゴンは仕様上、沿岸の領海（日本は 12 海里）および湾内水域を含みます（国土数値情報 N03 は陸地のみ）。写真管理用途では海沿い・埋立地・フェリー上の座標が判定不能になりにくい利点があります。
- **パレスチナ地域について**: Geofabrik の `israel-and-palestine` PBF には国レベル (`L2`) のパレスチナリレーションが存在しないため、現行の標準プロファイルでは `IL`（イスラエル）のみを抽出します。

---

## ライセンスとデータ帰属

- **本ツールのソースコード**: [MIT License](LICENSE)
- **出力データ（GeoJSON / パック等）**: 本ツールが処理する OpenStreetMap データは [Open Database License (ODbL)](https://opendatacommons.org/licenses/odbl/) に基づいています。生成データをアプリやサービスへ組み込む・配布する際は、`© OpenStreetMap contributors` の帰属表記など ODbL の条件に従ってください。
- **Geofabrik ダウンロード**: Geofabrik サーバーへの配慮として、本ツールは単一ストリーム順次ダウンロード・ファイル間待機（既定 5 秒）・明示的 User-Agent・再開対応（`-C -`）で動作します。大量取得時は `--delay-secs` や `--limit-rate` を適切に設定してください。
