# Sui 主网反编译与逐函数验证

2026-12-14 在 Windows 上核对了 7 组样本，包括 28 个普通包、201 个模块和 3,699 个函数。

**目前不能确认反编译结果与链上合约在所有输入和状态下逻辑一致。** 使用 Sui 1.84.0 逐包执行 `sui client verify-source`，27 个含函数的包均报告模块字节码不一致。唯一通过的是仅含无函数模块 `conditionals` 的依赖包 `0xe68e5b2ecf310786e6e7681be6c4a1a7fb9ab314d6a9919704415b835baa2248`，且有 `0x1`、`0x2` 单侧链接警告。完整模块不同本身也不足以认定业务逻辑错误。

## 前后对比

以 [PackageToMove 44f50ad](https://github.com/otctoken/PackageToMove/commit/44f50ad891b81485e630ab7f379653334e9bbb4d) 为基线，使用相同的输入、编译器和原地址重编译。表中每行包含该样本随附的普通依赖，按发布对象和版本计数。箭头左侧为基线，右侧为本轮结果。

| 样本 | 包 | 模块 | 函数 | 规范化指令一致 | 本轮仅模型匹配 | 完整模块一致 | 官方通过包数 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| authority | 9 | 37 | 847 | 437 → 533 | 314 | 7 → 9 | 1 |
| optimizer | 7 | 37 | 1,067 | 550 → 616 | 451 | 0 → 0 | 0 |
| friend-events | 5 | 37 | 628 | 426 → 474 | 154 | 0 → 0 | 0 |
| nested-match-loop | 3 | 40 | 666 | 491 → 508 | 158 | 0 → 10 | 0 |
| efbfd | 2 | 38 | 295 | 211 → 230 | 65 | 0 → 4 | 0 |
| modular-bounds | 1 | 10 | 168 | 68 → 106 | 62 | 0 → 3 | 0 |
| ac55 | 1 | 2 | 28 | 15 → 18 | 10 | 0 → 1 | 0 |
| **总计** | **28** | **201** | **3,699** | **2,198 → 2,485** | **1,214** | **7 → 27** | **1** |

- 规范化指令一致占比从 59.42% 提升至 67.18%。按原地址、模块和函数逐项对齐，新增 287 个一致函数，原有 2,198 个全部保留。原有 7 个完整一致的模块也全部保留。
- 201 个模块的模块集合、函数签名、可见性、entry、泛型约束、结构体和枚举布局、friend 表均通过本地对照。原始字节逐字节相同和反序列化后的 `CompiledModule` 相等在本次恰好是同一批 27 个模块。其内 6 个模块没有函数，其他 21 个合计 253 个函数。
- 其余 174 个模块与官方报告中的模块差异逐项对应。其中 31 个有函数的模块全部函数都已达到规范化指令一致，仍有模块级差异。9 个包出现单侧依赖链接警告。
- 实验性模型 `paired-instruction-v2-experimental` 的 `unverifiedBodies` 为 0。仍有 1,214 个函数仅能在模型假设下配对。该模型会跟踪操作数、分支、引用、调用和可能中止的操作，允许局部变量搬移及部分分支布局变化。未覆盖所有 VM 行为、gas、资源限制、依赖实现和历史协议环境。所有报告保留 `semanticEquivalenceProven: false`。

## 依据和输入

1. 从 [Sui 主网 GraphQL](https://graphql.mainnet.sui.io/graphql) 按 `object(address, version) { asMovePackage }` 重新读取每个包。28 个对象的 ID、版本、digest 及 201 个模块的名称集合和 SHA-256 均与 [固定样本](../tests/fixtures) 一致。读取时服务返回的 checkpoint 在 355724232 至 355724325 之间。7 个升级包的发布 ID 与模块原始地址不同，比较时分别处理。
2. 采用仓库内基于 [MystenLabs 26c78168](https://github.com/MystenLabs/sui/tree/26c78168d2be95e0686b8a604b3ad0ec763829c2/external-crates/move) 的本地修改版引擎。统一指定 Sui CLI `1.84.0-9dc25070cf2e` 和该提交的构建框架，未恢复各包发布时的工具链。只读检查主网，未签名、发布或发送交易。
3. [官方比较器](https://github.com/MystenLabs/sui/blob/9dc25070cf2ed18bcda1ebb095f39708638195a8/crates/sui-source-verification/src/compare.rs) 核对包的模块集合和完整 `CompiledModule`，处理根包零地址并比较依赖链接。只在一侧出现的链接会产生警告。[官方入口](https://github.com/MystenLabs/sui/blob/9dc25070cf2ed18bcda1ebb095f39708638195a8/crates/sui-source-verification/src/lib.rs) 按包验证，本轮对每个普通依赖单独调用。本地严格模式只比较原地址的模块集合和内容。
4. [Move 字节码验证器](https://github.com/MystenLabs/sui/blob/9dc25070cf2ed18bcda1ebb095f39708638195a8/external-crates/move/crates/move-bytecode-verifier/README.md) 检查单个程序合法性。[规范化函数比较](https://github.com/MystenLabs/sui/blob/9dc25070cf2ed18bcda1ebb095f39708638195a8/external-crates/move/crates/move-binary-format/src/normalized.rs) 检查指令和跳转表，忽略局部变量声明表。本项目还显式检查被调函数的参数、返回类型。规范化一致不等于逐字节一致。

局部变量名、常量的源名称和注释不要求恢复。保留字节码中存在的函数和类型标识，以免把不同调用目标、外部接口或链上类型身份混为一谈。允许内部符号改名也必须保持所有引用的一一对应，本轮没有为强行匹配而忽略调用路径。

## 修复和反例

- **枚举解包**。构造了一段通过字节码验证的测试指令，它检查输入 B 的标签，却从输入 A 解包。旧版仅按变体标签合并成对 B 的一次匹配，可能读错值或漏掉 A 的标签检查。按 [VM 执行逻辑](https://github.com/MystenLabs/sui/blob/9dc25070cf2ed18bcda1ebb095f39708638195a8/external-crates/move/crates/move-vm-runtime/src/execution/interpreter/eval.rs)，现在要求匹配的类型、变体、引用来源一致，不能可靠还原的解包会阻止输出。未发现这 7 组主网样本触发该反例。
- **泛型及求值顺序**。从字节码补回结构体、枚举、空向量和嵌套类型实参。保留原始函数定义顺序、比较操作数顺序及短路表达式括号。依据 [编译器的求值顺序](https://github.com/MystenLabs/sui/blob/9dc25070cf2ed18bcda1ebb095f39708638195a8/external-crates/move/crates/move-compiler/src/hlir/translate.rs)，仅在下一条普通调用的最后一个参数立即使用单返回值时合并嵌套调用。8 函数的 [泛型样本](../tests/fixtures/generic-constructors.move) 整个模块逐字节相同。
- **断言**。识别原字节码的失败跳转、按序释放的局部引用和错误码。在 `assert!` 的惰性错误参数中保留这些释放操作，避免在成功路径提前执行。将成功分支移出条件之前须确认它一定离开当前控制流。原地址 `ac55::ll` 模块现在逐字节一致。
- **校验**。[源码覆盖检查](../src/coverage.rs) 分别检查每个函数及可用的两种源码版本，防止不同函数的调用次数互相抵消。[比较器](../src/bin/compare_project.rs) 拒绝缺失、重复、错误命名和同地址额外模块。回归测试包含改变泛型、算术和转换、替换调用、移除未使用的 friend 及跨输入解包。
- **下载版补测**。首次回归仅对 efbfd 检查了原地址版。随后用本地优化版的网页导出逻辑重新生成 7 组样本的两种 ZIP，在独立目录解压并编译。新建版和原地址审计版各 7/7 通过，每种模式的 201 个模块身份和 friend 权限均符合导出预期。7 组新建版均通过离线发布输入检查。未验证已部署网站生成的旧 ZIP。
- **测试边界**。链上没有随附原作者的业务测试。另在 ac55 重建工程运行 [4 个 Move 用例](../tests/fixtures/ac55-smoke.move)，阶梯取整、封装解封和 101、112 两个中止码均通过。严格模式仍拒绝存在差异的 `session` 模块。

## 复验

从仓库根目录运行下列命令。需要 Rust、Node.js 和可用的 Sui CLI。每次回归使用全新的输出目录。

```sh
npm ci
cargo build --locked --bin verify_package --bin compare_project
cargo test --locked --lib
cargo test --manifest-path tests/decompiler-engine/Cargo.toml --lib
npm run test:generic-roundtrip
npm run test:authority-roundtrip -- .research/check-authority
npm run test:optimizer-roundtrip -- .research/check-optimizer
npm run test:friend-events-roundtrip -- .research/check-events
npx tsx scripts/test-optimizer-roundtrip.ts --fixture tests/fixtures/nested-match-loop-project.json .research/check-nested
npm run test:roundtrip -- .research/check-efbfd
npm run test:math-roundtrip -- .research/check-math
npx tsx scripts/test-standalone-roundtrip.ts tests/fixtures/exact-ac55.json .research/check-ac55
```

对新的下载项目选择**原地址审计版**。下例把审计工程放在仓库下的 `audit` 目录，比较器路径相对于启动命令的目录解析。Windows 使用 `target/debug/compare_project.exe`。

```sh
node audit/verify.mjs --compare-project target/debug/compare_project
node audit/verify.mjs --compare-project target/debug/compare_project --require-exact-bytecode
npm run verify:official-source -- audit --toolchain <absolute-sui-binary>
```

默认的 `node audit/verify.mjs` 只统计相同模块字节并检查构建、权限和测试。指定比较器后，会在测试编译覆盖普通构建之前对照所有函数。检查 `validation.json` 内的 `instructionComparison.summary` 和逐函数 `instruction-comparison.json`。严格模式遇到完整模块差异会在测试前返回非零退出码。官方命令单独输出 `official-source-validation.json` 和逐包日志。

后续复核优先看 `optimizer` 和 `clearing_house` 模块，分别还有 166 和 68 个函数仅模型匹配。建议先固定实际发布编译器和依赖版本，再对照相同输入下的返回值、中止位置与代码、对象写入和事件。新包的地址、类型身份与初始化需单独验证。
