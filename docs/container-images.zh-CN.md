# Palpo 容器镜像发布

[English](container-images.md) · [Compose 部署](../deploy/docker/README.md)

每个发布标签均包含 Linux amd64 和 arm64。快照只推送到
`ghcr.io/palpo-im/palpo`。发布 GitHub Release 时还会推送到
`docker.io/palpo/palpo`。两个仓库都需要允许匿名拉取。

| 来源 | 除 `sha-<7 位短 SHA>` 外的标签 |
| --- | --- |
| main 推送或手动构建 main | `edge`、`main` |
| 手动构建其他分支 | 规范化分支名，如 `release-1.x` |
| 稳定版 `v0.6.0` | `0.6.0`，符合条件时更新 `0.6`、`latest` |
| 稳定版 `v1.2.3` | `1.2.3`，符合条件时更新 `1.2`、`1`、`latest` |
| 已有 `v1.2.0` 后补发 `v1.1.1` | `1.1.1`，符合条件时更新 `1.1` |
| SemVer 预发布版或 GitHub 标记的预发布版 | 仅精确版本，如 `1.2.0-rc.1` |
| 非 SemVer Release | 安全的原标签，如 `nightly` |
| 合入 main 的 PR | 仅在运行器本地构建并验证版本，不发布任何标签 |

按全部已发布稳定版的 SemVer 比较，只有所在版本系列的最高版本才能更新对应浮动标签。
0.x 永远不生成 `0`。只有最高稳定版同时被 GitHub 指定为最新 Release 时才更新
`:latest`，两者不一致时保留原值。首次稳定发布前或跟踪 main 时，请显式执行
`docker pull ghcr.io/palpo-im/palpo:edge`，也可使用 `:main`。
若快照摘要提示遗留 `:latest`，请发布首个稳定版接管或在相应仓库清理旧标签。

SemVer 去掉前导 `v`，构建元数据中的 `+` 改为 `_`。其他名称中的连续非法字符
替换为 `-`，去掉开头的点和短横线。保留名及类似版本号的分支名会加上
`branch-` 或 `release-` 前缀。命名时请避免转换后重名。

## 固定版本与升级

在发布说明或 Actions 摘要中复制**对应仓库的多架构清单摘要**，用完整的 64 位十六进制值
替换下方占位符。

```sh
docker pull ghcr.io/palpo-im/palpo@sha256:<digest>
```

使用 Compose 时，在 `deploy/docker/.env` 设置
`PALPO_IMAGE=ghcr.io/palpo-im/palpo@sha256:<digest>`。
更换摘要前请阅读[升级步骤](../deploy/docker/README.md#upgrading)，保留旧摘要以便回滚。
同一提交重新构建后摘要也可能变化。

## 发布与恢复

1. 在 Actions Secrets 中设置 `DOCKERHUB_USERNAME` 为令牌所有者的 Docker ID，
   `DOCKERHUB_TOKEN` 为对 `palpo/palpo` 有读写权限的 Docker Hub Access Token。
   轮换时先创建新令牌，更新 Secrets，验证正式发布及匿名拉取成功后撤销旧令牌。
   缺少凭据、登录或推送失败都会导致正式发布失败。
2. 发布 GitHub Release。推送稳定版本标签会启动独立的二进制工作流，该工作流使用
   Actions 令牌发布草稿后显式调度镜像工作流。仅推送标签不会直接构建镜像。
3. 重试时从 main 运行 **Publish container images**，填写完整的 `release_tag`（保留原有的
   `v`）。工作流拒绝不存在或仍为草稿的 Release，测试并构建标签指向的提交，
   获得发布锁后再次核对。留空则发布所选分支的快照。
4. 在摘要中检查架构、拉取命令、全部标签和摘要。每个多架构清单都由 Cosign 签名。
   正式发布会匿名拉取两个仓库的镜像并运行 `/var/palpo/palpo --version`。
   若仅部分推送成功，修复故障后重跑同一版本。发布说明只替换
   `palpo-docker-images` 标记内的内容。
