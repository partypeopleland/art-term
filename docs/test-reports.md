# 固定測試報告

從專案根目錄選擇這次改到的平台，執行一個指令：

```text
python scripts/test-report.py win
python scripts/test-report.py apk
python3 scripts/test-report.py host
```

只有明確指定 `all` 才嘗試三個平台：

```text
python scripts/test-report.py all
```

Windows 與 APK 使用現有 PowerShell 原生回歸入口；APK 需要既有的 Windows EXE、Android 模擬器及相關工具。Linux Host 使用現有官方 Runtime 與 Host fixture 入口，不在這個指令內編譯 Rust。各入口的準備條件與測試邊界仍以 [Windows](platforms/windows-regression.md)、[Android APK](platforms/android-regression.md)及 [Linux Host](platforms/linux-regression.md) 說明為準。

Ubuntu TUI 的 Rust 單元測試由既有 GitHub Actions CI 執行；需要真 TUI 操作時，另外依 [TUI 功能回歸](platforms/tui-regression.md)準備候選執行檔與專用測試環境。本指令的 Linux Host 分頁只顯示實際執行的 Runtime／Host fixture，不把它當成 TUI 已驗證。

每次執行都覆寫 `docs/test-reports/latest/index.html`。直接開啟 HTML 即可看總覽及 Windows、Android APK、Linux Host 分頁：左側是功能情境清單，右側是這次實際的測試與錯誤，並可只看失敗。未選擇或無法在目前主機執行的平台標示 `NOT_RUN`；缺少結果檔或測試失敗時，指令回傳非零。`all` 若在單一 Windows 或 Linux 主機執行，無法執行的另一平台會標示 `NOT_RUN` 並回傳非零，不會冒稱完整全綠。

最新 HTML 是本機測試產物，已加入 `.gitignore`，不會每次自動傳送。要查看報告時，再請 AI 提供這個檔案即可。情境清單的範圍以 [功能測試矩陣](refarch/test-matrix.md)為依據；情境本身不代表當次已通過，請看右側的結果及來源版本。
