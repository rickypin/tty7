## Phone app

Watch and drive this computer's panes and agents from your phone. On the computer, open **Settings → Mobile**, turn on **Allow phone access** and click **Show code**, then pair from the app by scanning the code or pasting it.

- **iPhone**: this fork's iPhone build goes out over TestFlight internal testing, to the maintainer's team only. There is no public link: its signing team and bundle id live in `mobile/src-tauri/tauri.ios.conf.json`.
- **Android** (arm64): on the phone, download `tty7-<version>-android-arm64.apk` from the newest [`mobile-v*` release](https://github.com/l0ng-ai/tty7/releases?q=mobile-v&expanded=true) and open it. Android asks once to allow installing apps from your browser or file manager. A later APK installs over it and keeps your paired machines.
