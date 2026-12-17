# MBA 本地 CI 交接（临时文件，不合并）

你是运行在 M3 MacBook Air 上的 coding agent。任务：在这个仓库和这台 MBA 上完成 tty7 PR #44 的 macOS 本地 CI 等价验证，包括环境检查/必要的用户级工具安装，并回报结果。不要修改产品代码或测试，不要提交/推送/合并，不要碰真实 tty7 配置或 live tty7-server。

## 背景与版本

- 目标代码版本：commit `695de93b`（PR #44 / `epic/tty7-rf4-virtual-agent-sessions`）。
- 当前分支 `handoff/tty7-rf4-mba-ci` 在该版本上只多了一个临时文件 `HANDOFF-MBA-CI.md`（本文件）；不得把本文件视为产品改动，也不要合并此分支。测试的就是与 `695de93b` 相同的产品代码。
- 先验证当前检出：
  ```bash
  pwd
  git status --short
  git rev-parse --short HEAD
  git diff --name-only 695de93b HEAD
  ```
  `git status --short` 应为空；`git diff --name-only 695de93b HEAD` 应只输出 `HANDOFF-MBA-CI.md`。如果仓库不在这个分支/版本或有其它改动，先停下报告，不要自行切换/重置。

## 安全约束

- 不执行 `tty7 server start/stop/restart`，不 kill 或重启任何已有 `tty7-server`，不向任何 tty7 socket 发消息。
- 不读写真实 `~/.config/tty7` 或真实 agent 配置；`scripts/test.sh` 自己会使用隔离的 HOME/XDG/TMPDIR 并清掉继承的 `TTY7_*`。所有构建/测试都通过 `scripts/test.sh` 跑，不绕过它裸跑 `cargo test`。
- 不打印/读取任何 token、凭据、SSH 私钥；不需要 GitHub 登录（可选 rehearsal 使用公开下载 URL）。
- 不要用 `sudo` 安装系统软件；只允许在用户目录安装 rustup/cargo-nextest 等用户级工具。遇到需要管理员权限/交互的操作（例如安装 Xcode Command Line Tools）、macOS 版本低于 14、磁盘不足或工具安装失败时，先停下报告用户。
- 不要编辑任何 tracked 产品文件，不要 `git commit`/`git push`，不要合并 PR。

## Step 1 环境检查与准备（记录所有输出）

1. **系统/架构**
   ```bash
   uname -m
   sw_vers -productVersion
   ```
   `uname -m` 必须为 `arm64`。记录 macOS 版本；若主版本低于 14，停止并报告用户（仓库测试范围为 macOS 14+，不要未经确认继续）。

2. **Xcode Command Line Tools**
   ```bash
   xcode-select -p
   clang --version
   ```
   若 `xcode-select -p` 失败，运行 `xcode-select --install` 会弹出交互安装界面；告知用户需要手动完成并停下等待。不要绕过。

3. **Rust 工具链（仓库 `rust-toolchain.toml` 固定 1.96.0）**
   ```bash
   rustup --version
   rustc --version
   cargo --version
   ```
   若 `rustup` 不存在：先停下报告（如用户已明确授权安装 rustup 才可安装用户级 rustup，不要 sudo）。
   若 `rustup` 存在，在仓库根目录运行：
   ```bash
   rustup toolchain install 1.96.0 --profile minimal --component clippy,rustfmt
   rustc --version
   cargo clippy --version
   cargo fmt --version
   ```
   确认 `rustc --version` 使用 1.96.0，且 clippy/rustfmt 可用。

4. **cargo-nextest（CI 固定 0.9.152）**
   ```bash
   cargo nextest --version
   ```
   若缺失或版本不是 `0.9.152`：
   ```bash
   cargo install cargo-nextest --locked --version 0.9.152
   ```
   确保 `$HOME/.cargo/bin` 在 PATH 中，再确认 `cargo nextest --version` 为 0.9.152。安装可能需几分钟；失败则保留错误并报告。

5. **perl**
   ```bash
   perl -v
   ```
   应可用（macOS 自带）；不可用则报告。

6. **磁盘**
   ```bash
   df -h .
   ```
   需要至少约 15 GiB 空闲（建议 20 GiB 以上）；不足时停止并报告，不要未经用户允许删除文件。

7. **可选 Node**
   ```bash
   node --version 2>&1 || true
   ```
   若 Node >= 22.6，Pi fake-host 测试会实跑；若没有或版本较旧，相应测试应跳过（不阻塞），只需记录版本，不要为此安装 Node。

## Step 2 运行 macOS CI 等价验证（从仓库根，按顺序）

每一步记录完整命令、退出码和关键结尾输出。可以用 `set -o pipefail` 配合 `tee` 存日志到 `/tmp/tty7-mba-ci/`。若某一步失败，不要修改产品代码，记录错误摘要，并继续执行其它可独立运行的检查，最后统一报告。

1. **默认全量 CI（build / nextest / e2e / doc / updater）**
   ```bash
   bash scripts/test.sh --target aarch64-apple-darwin
   ```
   期望结尾：`test.sh: all passed: build nextest e2e doc updater`。记录 nextest 的 `Summary [...] N tests run: N passed, N skipped`。

2. **clippy**
   ```bash
   bash scripts/test.sh --target aarch64-apple-darwin clippy
   ```
   期望结尾：`test.sh: all passed: clippy`。

3. **格式**
   ```bash
   cargo fmt --check
   ```
   期望无输出、exit 0。

4. **文档**
   ```bash
   bash scripts/doc-lint.sh
   ```
   期望 `doc-lint: ok ...`。

5. **Host boundary**
   ```bash
   bash .github/scripts/check-host-boundary.sh
   ```
   期望 `host boundary clean: ...`。

6. **可选但建议：Handoff rehearsal（对应另一个 macOS CI job）**
   ```bash
   mkdir -p /tmp/tty7-upstream
   curl -fL -o /tmp/tty7-upstream/tty7-server-macos-aarch64 \
     https://github.com/l0ng-ai/tty7/releases/download/v26.10.0/tty7-server-macos-aarch64
   echo "8546c6d5dd38525fe0585d289e290f5a2f68444fd7ff14d0dd82ae753fa4754f  /tmp/tty7-upstream/tty7-server-macos-aarch64" | shasum -a 256 -c -
   chmod +x /tmp/tty7-upstream/tty7-server-macos-aarch64
   bash scripts/test.sh --target aarch64-apple-darwin --threads 1 \
     --handoff-from /tmp/tty7-upstream/tty7-server-macos-aarch64 rehearsal
   ```
   记录实际结果。如果公开下载/校验因网络问题失败，记录为 skipped/blocked 及原因，不要把它当作核心 CI 失败，但必须在报告里说明。

7. **可选 cargo deny（仅当系统已有 cargo-deny；不强制安装）**
   ```bash
   cargo deny --workspace --locked check bans licenses sources
   ```
   若没有安装 cargo-deny，记录未跑即可。

8. 完成后再次检查：
   ```bash
   git status --short
   git diff --name-only 695de93b HEAD
   ```
   应仍无产品文件改动；`git diff --name-only` 仍只有 `HANDOFF-MBA-CI.md`。

## Step 3 输出报告（中文，结构化）

请按以下结构汇报：

1. **机器/系统**：macOS 版本、架构（应为 arm64）、Xcode CLT 路径/版本、rustc/cargo/clippy/rustfmt 版本、cargo-nextest 版本、perl、Node 版本（或 none）、磁盘剩余空间。
2. **仓库**：路径、分支、HEAD commit、`git diff --name-only 695de93b HEAD`。
3. **检查结果**：每条命令、退出码、关键结尾/Summary 行：
   - `scripts/test.sh` 的 build/nextest/e2e/doc/updater 结果及 nextest passed/skipped 数字
   - clippy
   - fmt
   - doc-lint
   - host-boundary
   - optional rehearsal（通过/失败/skipped 原因）
   - optional cargo deny（通过/未跑）
4. **失败/跳过项**：给出完整命令、退出码、关键错误行；不要自行修改代码。若全部核心步骤通过，明确写出通过结论和未跑/跳过项。
5. **约束确认**：确认未触碰 live tty7/server、未修改产品代码/测试、未 commit/push/合并。

如果中途遇到环境阻塞（Xcode CLT 缺失、macOS <14、磁盘不足、工具安装失败）或步骤失败，停在该检查点并给出清晰结论；不要尝试绕过测试或改动产品代码。
