# 跟随重置

[Codex Proxy RS](https://github.com/zyycn/codex-proxy-rs) 插件。账号周额度提前重置时，自动清零关联密钥的本周用量。一个账号可关联多个密钥，各自独立处理。

## 安装

支持 **官方 Codex Proxy RS ≥3.41.2 · Linux x86_64 / ARM64**，宿主须支持 RPC v7、Management v2 和 Maintenance v1。

1. 打开宿主的 **插件管理 → 安装插件 → GitHub**。
2. 填写 `vtumi/CPR-key-reset-follow`，标签留空，选择对应架构的正式版安装包。
3. 安装并启用后，点击“添加关联”，选择密钥和它在宿主中实际使用的 Codex 账号。

也可从 [Releases](https://github.com/vtumi/CPR-key-reset-follow/releases) 下载安装包和 SHA-256 校验文件，核对后上传安装。

## 使用

列表显示本周额度、预计重置时间和状态，支持搜索、排序和批量删除。时间按浏览器本地时区显示。

- 新建或重新启用关联时只记录当前周期，不补做清零。
- 禁用和删除仅影响插件关联。批量删除遇错停止。
- 插件通常每 5 分钟检查一次。上游可能到下次使用才固定周期，等待期间不会重复清零。
- 清零不可撤销。结果未知时停止自动重试。

[贡献指南](CONTRIBUTING.md) · [设计文档](docs/design.md) · [Apache-2.0](LICENSE)
