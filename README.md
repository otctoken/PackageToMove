# SuiScope

可部署到 Vercel 的 Sui Move Package 分析器。输入链上 Package ID，即可递归查看依赖、模块 ABI、原始 Bytecode IR，以及从 `.mv` 字节码重建的完整 Move 源码视图（包括 private/internal `fun`）。

## 反编译原则

最新实测见 [2026-12-14 主网反编译与逐函数验证](docs/decompiler-audit-2026-12-14.md)。
报告分别列出规范化指令、限定模型、完整模块和官方源码验证结果，并说明如何复验下载包。

- 链上 `.mv` 字节码和 Bytecode IR 始终是唯一真相；源码视图不是原始源码证明。
- `/api/decompile` 是 Rust Vercel Function。它自行从 Sui GraphQL `MoveModule.bytes` 获取指定模块，解析并通过官方 Move bytecode verifier 后才反编译，浏览器不能提交任意字节码替换链上输入。
- 主引擎基于固定 Sui commit 的 Rust `move-decompiler`，使用本仓库的控制流、求值顺序和源码渲染修复，关闭字节码优化。
- 反编译尝试重建常量、调用、引用写入、分支、循环和 Abort；覆盖检查是必要条件，不是语义等价证明。已知仍有复杂表达式和历史语言版本无法正确重编译的情况。
- Rust 服务或覆盖检查失败时，前端拒绝输出完整源码，不会降级到未经同等级验证的反编译结果。
- 原始变量名、注释、源码排版和编译前已优化掉的表达式不在字节码中，因此不属于可恢复语义。

## 功能

Download All 默认选择“新包构建版”，也可选择保留链上地址的“原地址审计版”。新包版只迁移
主包模块路径，保留地址常量、字符串及外部依赖身份，并把未迁移源码放在
`audit/sources/`。这不是找回部署前原工程：原测试、编译配置和锁文件不一定
能从链上恢复。新包初始化和既有对象兼容性需单独检查。

两个版本均包含 `verify.mjs`。解压后执行 `node verify.mjs` 运行构建、测试并
输出日志及 `validation.json`，失败会返回非零退出码；不会发送交易。
新包版附依赖 `Published.toml`，验证脚本还会离线生成并检查 `publish-input.json`，
确保第三方依赖保持已发布身份，不混入主包发布内容。
“测试命令成功但用例数为零”不代表业务测试通过，构建成功也不证明逻辑等价。

原地址审计版还会统计重编译后原始字节相同的模块。要做逐函数对比，在仓库内运行
`cargo build --locked --bin compare_project`，然后在解压目录运行
`node verify.mjs --compare-project <本地比较器路径>`。加上 `--require-exact-bytecode`
可要求原地址模块集合和完整 `CompiledModule` 都相同。详细结果写入
`instruction-comparison.json`，依赖链接另用官方工具检查。

涉及 `friend` 与 2024 语法混用时，`sources/` 为明确标注的构建适配副本，
未改动的审计视图保存在每个模块的 `auditSourceFile` 路径。`verify.mjs` 会
逐模块比较重编译 friend 列表，增删或缺失均失败；不能直接认为
`public(package)` 与 `public(friend)` 等价。存在未使用的显式 friend 时，优先由同一语法树
输出 legacy 语法以保留声明。默认权限校验不允许空模块例外。
详见 [friend 修复记录](docs/friend-events-regression.md)。

- Mainnet / Testnet / Devnet
- 递归解析直接及传递 Package 依赖
- 展示模块、结构体、公开函数和内部函数
- 重建函数调用、常量、分支、循环、局部值、字段读写和结构体构造，失败时保留链上反汇编
- 下载 `.move` 与 `.mv.disasm`
- 多个父包请求同一原始包的不同版本时，按链上 linkage 的 `originalId` 选择当前依赖图明确请求的最高版本，并校验对应发布对象的地址、版本和模块哈希。审计版和新包版的 `manifest.json` 均保留各父包声明和实际选用的地址、版本，便于核查历史调用。
- Download All 导出 Move.toml、主包 sources/、dependencies/<包地址>/ 下各依赖的 Move.toml 与 sources/，并附字节码哈希和版本清单。依赖不能混入根包 sources/，否则改变包归属。
- `0x1`～`0x8` 按地址跳过反编译。两种导出的根包和依赖都使用 `manifest.json` 中记录的官方 Sui v1.84.0 构建框架提交来解析 `std`、`sui` 和所需的 `sui_system`。清单另存链上 linkage 版本，历史框架实现仍需独立核对。
- Rust Vercel Function 主反编译器，完整反编译采用 fail-closed 准入
- 展示字节码 SHA-256、指令、常量、Abort、分支、后向分支、泛型调用和写引用统计
- 不使用 AI 优化模式，不需要第三方反编译 API 或 API Key
- 响应式界面，可直接部署到 Vercel

## 本地运行

```bash
npm install
npm run dev
```

打开 <http://localhost:3000>。

质量检查：

```bash
npm test
npm run lint
npm run build
cargo test --lib
cargo check --target x86_64-unknown-linux-gnu --bin decompile
```

真实 Move 重编译回归（另需 Sui CLI，不包含在快速 `npm test` 中）：

```sh
cargo build --bin verify_package --bin compare_project
npm run test:generic-roundtrip
npm run test:roundtrip
npm run test:optimizer-roundtrip
npm run test:math-roundtrip
cargo test --manifest-path tests/decompiler-engine/Cargo.toml --lib
```

该回归对 efbfd 主包及普通依赖的 295 个函数逐项检查，输出原始/重编译字节码哈希和
逐函数指令诊断。已修复引用赋值临时变量内联导致的调用顺序反转。
本轮与其他固定样本的结果见 [主网复验表](docs/decompiler-audit-2026-12-14.md)。
通用求值顺序保护会保留必要的中间值，防止读取或调用被延后到写入/其他调用之后。
实验性模型不证明 gas、历史框架实现或新包地址迁移等价，不放宽生产下载准入。
详见 [56 项差异逐项复核](docs/efbfd-instruction-review.md)。

optimizer 回归固定主包 `0x9a47ef4d425ce68377101118acdd60025f4af587f52ebd6df69b824d7d0fa08b`
及其 6 个普通依赖的原始字节码，共 37 模块、1067 函数。它检查完整覆盖、两种导出
模式的构建/测试命令、friend 权限表，以及原地址模式的逐函数指令对照。
引擎测试使用独立 manifest，因为裁剪后的上游工作区没有收录全部上游测试包。
详见 [optimizer 修复与验证范围](docs/optimizer-regression.md)。

## 重新构建 WASM

修订后的 Zig 源码保存在 `vendor/move-decompiler-zig`。使用 Zig 0.15.x：

```bash
cd vendor/move-decompiler-zig
zig build test
zig build wasm
```

然后将 `zig-out/bin/move_decompiler.wasm` 复制到 `public/move_decompiler.wasm`。

本仓库在上游单遍结构化算法之上修复了循环内分支汇合：普通的 join edge 不再被错误打印为 `break`，两个分支也不会重复或吞掉公共后续代码。详见 `vendor/move-decompiler-zig/PATCHES.md`。

## 部署到 Vercel

1. 将仓库推送到 GitHub。
2. 在 Vercel 选择 **Add New → Project** 并导入仓库。
3. Framework Preset 选择 **Next.js**。
4. 点击 **Deploy**。

Vercel 会从根目录的 `Cargo.toml` 构建 `api/decompile.rs` Rust Function，同时构建 Next.js 前端。默认使用公共 Sui GraphQL 节点；生产流量较大时，可参考 `.env.example` 配置自己的 GraphQL 服务商节点。

## 数据限制

旧版测试中“6 个未确认”“5/37 完整模块一致”的解释，以及当时的通用回归范围，见
[通用适配与验证结果](docs/general-compatibility.md)。规则按语法和字节码应用，不按合约地址放行。

完整验证流程及 MystenLabs 固定版本源码依据见 [逻辑等价与官方源码验证](docs/source-equivalence.md)。
对原地址审计工程可运行 `npm run verify:official-source -- <audit-project>`，逐包调用官方
`sui client verify-source`；原始编译器无法自动恢复时会失败，可显式指定 `--toolchain <sui-binary>`
进行指定版本下的核对。指定编译器通过不代表已经恢复原始工具链。

- GraphQL 使用 `object(address, version) { asMovePackage }` 精确读取包，不使用会追踪升级的 `package(address)`。前后端校验包地址、版本和模块字节码哈希。
- 下载文件是**待验证的重建项目**，不是已验证的可部署产物。manifest.json 明确记录 `buildVerified: false` 和 `semanticEquivalenceVerified: false`。链上不含原作者的测试专用代码。
- 旧方案反编译框架源码有 friend 权限、条件表达式类型、标识符和框架编译属性等构建失败。现改用官方系统依赖，目标 ac55 包的实际导出已构建成功，额外添加的 4 项冒烟测试通过；不能据此承诺所有业务合约等价或可重新部署。不得为了编译通过扩大权限或删除逻辑。
- 本次主网包身份核对和实际构建记录见 [验证报告](docs/exact-package-validation.md)。

- 单次分析最多递归 120 个 Package，防止异常依赖图耗尽 Serverless 执行时间。
- 字节码反编译恢复的是链上指令的可读视图，不能证明文本与未知原始源码一致。
- 要验证重新生成的源码，应使用匹配版本的 Sui Move 编译器重新编译，并逐字节比较生成模块；仅“能够编译”不代表语义一致。
