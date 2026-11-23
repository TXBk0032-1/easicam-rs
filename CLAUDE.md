# easicam-rs

- 目前项目属于早期开发阶段，无需担心部署影响，因此可以任意重构以获得更大的收益。（项目公开之后删除这一条。）

## 语言

- 代码注释（含文档注释 `//!`、`///`）用中文。
- 回答用户一律用中文，包括工作中途的进度说明、过程总结和结尾汇报。

## 提交

- 提交信息遵循 Conventional Commits：`<type>(<scope>): <描述>`，描述用中文。type 用 `feat`、`fix`、`perf`、`refactor`、`test`、`docs`、`chore` 等；scope 是改动所在的部分，如 `ui`、`stylus`、`eraser`、`input`、`render`、`camera`、`session`、`examples`。
- 原子化提交：一个提交只做一件事，单独也能构建并通过测试；无关的改动分成多个提交，不要把几件事写进一条提交信息。
