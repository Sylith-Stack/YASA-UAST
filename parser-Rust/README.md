# uast4rs（MVP-0 最小 Rust UAST Parser）

`uast4rs` 是 YASA-UAST 的 Rust 解析器二进制原型。本版本仅实现已评审通过的
**MVP-0 垂直切片**（详见 `work/rust/rust-support-spec.md` §0.4/§8.1）：

```text
main + fn/let/call/member + format!/println! + Command 链
+ PackageDeclaration(packageName) + loc(codepoint)/_meta 最小契约
```

> 后续 U3/U4 会再扩展完整语法映射、模块/Cargo 完整 fallback（`toml` +
> `cargo_metadata` crate）、golden/资源限制测试等；当前不包含这些范围。

## 安全红线

- 只读取源码文本；项目模式可选执行只读的
  `cargo metadata --no-deps --format-version 1 --offline`；
- **绝不**执行目标项目的 `cargo build/check/run/test`、`build.rs`、proc-macro
  或任意目标代码；
- 只写 `--output` 指定路径（不向目标项目写 `target/` 或源码；测试已验证）。

## 构建

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd parser-Rust
CARGO_TARGET_DIR=/tmp/rust-parser-target cargo test --offline
CARGO_TARGET_DIR=/tmp/rust-parser-target cargo build --release --offline
```

## CLI

```text
uast4rs --rootDir <dir|file.rs> --output <json>
        [--singleFileParse[=true|false]]
        [--metadata <cargo-metadata.json>]
        [--no-cargo-metadata]
        [-j <n>] [-v]
        [--version] [--help]
```

- `--rootDir <path>`：项目目录，或单文件模式下的 `.rs` 文件路径；支持 `--rootDir=...` 写法。
- `--output <path>`：输出 JSON 路径，`-` 表示写到 stdout；支持 `--output=...` 写法。
- `--singleFileParse[=true|false]`：单文件模式；也可以只写 `--singleFileParse`（默认为 true）。
  当前也支持 `--rootDir` 直接传文件路径时自动按单文件解析。
- `--metadata <json>`、`--no-cargo-metadata`：Rust/Cargo 项目元数据控制；默认只读执行
  `cargo metadata --no-deps --format-version 1 --offline`，失败或指定 `--no-cargo-metadata`
  时使用目录扫描 fallback。
- `-j/--parallel <n>`：并行 worker 数提示（当前 MVP-0 实际为单线程执行）；接受 `-j4`、`-j 4`、
  `--parallel 4` 形式。
- `-v/--verbose`：向 stderr 输出解析进度信息，不改变 JSON 输出。
- 项目模式输出顶层 JSON
  `{ language, uastVersion, moduleName, workspace, crates, packageInfo, diagnostics }`；
  `packageInfo.files[absPath] = { node: CompileUnit, packageName }`。
- 单文件模式直接输出单个 `CompileUnit`。
- 输出路径均使用绝对路径；退出码：`0` 成功（项目模式单文件语法错误写
  `diagnostics` 并继续），`1` 参数/IO/单文件解析失败。

## MVP-0 输出契约（最小）

- `CompileUnit`：`language:"rust"`、`languageVersion:"2021"`（单文件默认且
  `_meta.editionInferred=true`）、`uri: modulePath`、`version:"0.1.64"`；
  `_meta` 固定最小字段：`crateName/crateDisplayName/modulePath/moduleName/
  isCrateRoot/isModRs/isOrphan/edition/targetKinds/packageName/isSingle/
  editionInferred/columnUnit/rustSchemaVersion`（解析失败另含 `parseError:true`）。
- **`PackageDeclaration` 使用 `packageName` 字段**（对齐
  `@ant-yasa/uast-spec` `definitions/core.ts`、Go parser 与 validator；
  `specification.md` 的 `name` 为文档不一致，已在 U1 修正）。
- **`loc` 列单位**：1-based Unicode code point（字符）列，`end` 排他；
  `CompileUnit._meta.columnUnit = "unicode_codepoint"`。
  > 待维护者确认：Coordinate 评审已同意先按该口径实现，若上游要求改为
  > byte/UTF-16 将按反馈调整。非 ASCII 测试见 `tests/fixtures/non_ascii.rs`
  > （`"中文😀"` start=13/end=18，后续 `t` start=24）。
- 表达式/语句映射（MVP-0）：
  - `fn`（简单参数/返回类型/`return`/尾表达式返回）、`let` 简单绑定、
    `VariableDeclaration`（参数 `variableParam=true`、`let` `isLet=true`）；
  - `Identifier`/路径嵌套 `MemberAccess`（`_meta.rustPath`/`pathSegments`）；
  - 普通/路径/方法 `CallExpression`（`rustPath`/`isPathCall`/`isMethodCall`/
    `rustMethod`）；
  - `format!`/`println!` 等宏还原为 `CallExpression`，`_meta` 含 `isMacro=true`、
    `macroPath`、`formatString`、`rawTokens`（2KB 截断）；格式串命名捕获生成
    `_meta.implicit=true` 的 `Identifier` 参数；
  - 最小 `use`（`VariableDeclaration` + `ImportExpression` + `isUse` 元数据）
    与内联/外联 `mod`（`ScopedStatement` + `isModule` 元数据）；
  - 简单类型映射：基础 `PrimitiveType`、`String`/泛型 `ScopedType`、
    `&T`/`*const T` `PointerType`、`Vec` `ArrayType`、`HashMap` `MapType`、
    元组 `TupleType`/`VoidType`、未知 `DynamicType`。
- 未支持的 Rust 语法在当前 MVP-0 中降级为 `Noop`（`_meta.unsupported=true`），
  不崩溃、不阻塞其它项；U3 再做完整映射/去糖。

## 测试覆盖

`tests/parser_tests.rs`（7 个测试）：

1. 单文件模式输出 CompileUnit + 非 ASCII loc codepoint 精确列号；
2. 项目模式 MVP-0 fixture（`tests/fixtures/mvp0`）：
   - `PackageDeclaration.packageName`（非 `name`）、`language:"rust"`、
     `_meta` 字段、`format!` 参数与命名捕获、`println!`、`Command` 链
     `std::process::Command::new(...).arg(...).arg(...).output()`、
     `std::env::args().nth(1).unwrap_or_default()`；
   - 不生成 `target/`、不产生 unsupported Noop；
3. 临时项目默认 `cargo metadata --no-deps --offline` 模式（验证不生成 `target/`）；
4. `--metadata` 文件输入模式；
5. 语法错误文件隔离（diagnostics + 其它文件仍解析，不生成 `target/`）；
6. 单文件最小 `use` / 内联 `mod` 映射；
7. `--singleFileParse=true`、`--rootDir=...`、`--output=...`、`-j2`、`-v` 的 Python 风格 CLI 参数。

U1 已新增/修正 UAST spec：
`specification/src/constants/index.ts` `LANGUAGE_KEYS` 加 `"rust"`；
`specification/src/definitions/core.ts` 修正 `VariableDeclaration.variableParam`
validator 使用 `assertValueType("boolean")`（原先误用 `assertNodeType` 导致递归
validator 误报）；`specification.md`/generator 补充 loc column 单位说明并修正
`PackageDeclaration` 文档字段为 `packageName`。

递归 validator 验证方式（本地已跑通）：在 `specification/` 执行
`npm install && npm run build` 后，用 `dist/definitions/index.js` 的
`NODE_FIELDS` + `dist/index.js` 的 `validate` 对 parser 输出逐字段递归校验；
当前 `mvp0` 项目输出与 `non_ascii.rs` 单文件输出均通过。
