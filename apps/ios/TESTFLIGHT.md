# Shipping OuraApp to TestFlight

The simulator dev harness (`OuraApp/build_run.sh`) is for quick local runs. TestFlight
needs a **signed device archive**. Everything below the signing step is scaffolded;
signing requires *your* Apple Developer account.

## No Mac? Use the GitHub Actions workflow (recommended)

`.github/workflows/testflight.yml` builds the signed device archive on a GitHub-hosted
`macos-15` runner and uploads it to TestFlight — **no Mac, no Xcode, no certificate
files**: signing is automatic and driven by an App Store Connect API key.

1. Create an App Store Connect API key (App Store Connect → Users and Access →
   Integrations → App Store Connect API → **+**), role **App Manager**, download the
   `AuthKey_<KEY_ID>.p8` (downloadable **once**).
2. Add three repository secrets (repo → Settings → Secrets and variables → Actions):
   - `APPSTORE_CONNECT_KEY_ID` — the 10-character key id
   - `APPSTORE_CONNECT_ISSUER_ID` — the issuer UUID shown above the key list
   - `APPSTORE_CONNECT_PRIVATE_KEY` — the full `.p8` PEM contents (base64 of the file
     also works; the workflow detects both)
3. Make sure the app `md.thomas.openoura` exists in App Store Connect and that its App ID
   has **HealthKit** enabled (`OuraApp.entitlements` requires it).
4. Repo → **Actions → TestFlight → Run workflow**: set `marketing_version` (default
   `0.1.3`), leave `build_number` empty to auto-assign `1000 + run number`, keep
   `upload = true`. Set `upload = false` to only produce a signed `.ipa` artifact.
   Set `unsigned_check = true` to validate the **device** build (archive without
   signing, no Apple account or secrets needed) — useful to check that the
   `ios-arm64` slice links before touching App Store Connect.

The archived build is the **model-free** spec (`project-ci.yml`): Rust `OuraCore.xcframework`
+ Swift app, no libtorch / `.ptl` models / bundled `oura.db`. That covers BLE ring sync,
the ring-clock anchoring and Research Export — i.e. the timestamp fix. The on-device
hypnogram / CVA / activity models still require the full `project.yml` build (see below).

Xcode Cloud (`.github`‑free, Apple-hosted) is the alternative; see `XCODE_CLOUD.md`.

## One-time
- **Apple Developer Program** membership ($99/yr).
- Register the App ID **`md.thomas.openoura`** and create the app in App Store Connect.
- Install xcodegen: `brew install xcodegen`.

## Build & upload (with a Mac)
Current upload version is configured as **0.1.3 (43)** in
`OuraApp/project.yml` and `OuraApp/project-ci.yml`.

```bash
# 1. shared Rust core → both device + simulator slices
./apps/ios/build-xcframework.sh

# 2. rebuild the activity model's mobile export (requires Python with torch 2.9)
#    fixes sparse-day peak detection; .pt/.ptl files are local, gitignored inputs
python tools/export_mobile.py automatic_activity_detection_3_1_11

# 3. generate the Xcode project from project.yml
cd apps/ios/OuraApp && xcodegen generate

# 4. open it, set your Team under Signing & Capabilities (or DEVELOPMENT_TEAM in project.yml)
open OuraApp.xcodeproj
#    then: Product → Archive → Distribute App → TestFlight & App Store
```
Or headless once a Team is set:
```bash
xcodebuild -project OuraApp.xcodeproj -scheme OuraApp -sdk iphoneos \
  -configuration Release archive -archivePath build/OuraApp.xcarchive
xcodebuild -exportArchive -archivePath build/OuraApp.xcarchive \
  -exportOptionsPlist ExportOptions.plist -exportPath build/export   # then upload with `xcrun altool`/Transporter
```

## Reproducing a phone's analysis on a computer

In the app: Sync → Help & diagnostics → **Export raw ring data**, then AirDrop/save the
`oura-ring-<date>.db` file. It is a self-contained SQLite copy of the phone's store (no auth
key). On the desktop it is a normal `--db` input:

```bash
./target/debug/oura --db ~/Downloads/oura-ring-20260911-0930.db dashboard --port 8099 --tz-offset 2
curl -s localhost:8099/api/summary | python3 -c 'import json,sys; s=json.load(sys.stdin); print(json.dumps(s["clock"], indent=1)); [print(n["ymd"], n["wake_ymd"], n["start"], n["end"], n["clock_source"]) for n in s["nights"][:5]]'
```

The `clock` block (per-boot ds range, sync window, anchors) and each night's `clock_source`
say whether a misdated night is a clock-anchoring problem or an analysis problem.

## Activity model regression checks

After changing the activity export, run `python -m unittest discover -s tools -p
test_mobile_activity.py` from the repository root. This checks sparse-day behavior
and exact full-model output parity through an export/reload. The TORCH-enabled
`StabilityTests` also exercise sparse days and a known workout in the iOS lite
runtime. Re-export before archiving: updating Swift alone does not replace an
older local `.ptl` file.

## Already handled
- App icon (`Assets.xcassets/AppIcon.appiconset`, 1024²).
- `Info.plist`: Bluetooth usage strings; `ITSAppUsesNonExemptEncryption=false` (AES ring
  auth is exempt); simulator platform pin removed so a device archive is valid.
- Device (`ios-arm64`) **and** simulator slices in `OuraCore.xcframework`.
- Both sim and device Release builds verified to compile + link.

## Still on you
- **Signing**: Team ID + a distribution provisioning profile (only you can do this).
- **Version bumps**: `MARKETING_VERSION` / `CURRENT_PROJECT_VERSION` in `project.yml`
  and `project-ci.yml` (the TestFlight workflow overrides both per run, so a manual bump
  is only needed for local archives).
- **Data**: the local `project.yml` build bundles `oura.db` when that gitignored file is
  present, which is useful for a personal TestFlight. The Xcode Cloud `project-ci.yml`
  build does not bundle `oura.db`, `.ptl` models, or LibTorch.
