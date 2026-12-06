# GPU 编码路径对比：Vulkan / VAAPI / AMF 调优

## 问题

在 AMD Radeon 780M（RDNA3, iGPU）上，把 4K 视频渲染成 H.264 时，哪条路径最快？
当前用的是 ffmpeg 的 `h264_amf`，4K 10 秒片段要 23.5 秒（0.43x），是整条流水线的瓶颈。

## 为什么重要

`mix_video` 的 4K 渲染决定了整条配音流水线最后一步的耗时。当前 `max_height=1080`
（默认降分辨率）绕开了瓶颈，但代价是丢失 4K 输出。如果能找到足够快的 4K 编码路径，
就可以去掉这个妥协。

## 已有证据（2026-12-06 实测，10 秒素材）

| 路径 | 结果 | 备注 |
| --- | --- | --- |
| `libx264` 4K | 41s | 0.24x，纯 CPU 软编 |
| `h264_amf` 4K | 23.5s | 0.43x，装 `amf-amdgpu 26.20`（含 `libamfrt64.so`）后可用 |
| `h264_amf` 1080p | 8.4s | 1.2x |
| `h264_amf` 720p | 5.3s | 1.9x |
| `h264_qsv` | 失败 | `Error creating a MFX session: -9`（无 Intel 设备） |
| `h264_nvenc` | 失败 | `Cannot load libcuda.so.1`（无 NVIDIA 设备） |
| `h264_vulkan` | 失败 | 正确配置 `-init_hw_device vulkan` + `hwupload=derive_device=vulkan` 后仍报 `Operation not supported` |

环境：Garuda Linux (Arch)、ffmpeg n9.1、RADV/Mesa 26.3.1、Vulkan 1.4.363。

## 待验证的假设

以下是**推测**，没有实测支撑：

1. **`h264_vaapi` 可能比 AMF 快**：VAAPI 走 Mesa 开源驱动，同样调用 VCN 硬件块，
   但少了 AMF 闭源封装层。有可能会比 ffmpeg 的 AMF 实现更贴合这套 Linux 环境。
2. **AMF 的 `Usage` preset 可能还有空间**：当前用的是 `-quality balanced -rc cqp -qp_i 23 -qp_p 23`。
   AMF 支持 `transcoding` / `lowlatency` / `quality` 等 usage，不同 usage 对 VCN 的调度不同，
   `transcoding` 可能显著快于 `balanced`。
3. **Vulkan 编码即使可用也未必更快**：`h264_vulkan` 是用 compute shader 在通用 shader 核上
   实现编码，而非走 VCN 专用块；固定功能硬件通常比 compute 实现更高效。这是理论判断，
   如果 Vulkan 路径被修好，仍需实测才能定论。

## 怎么验证

1. `h264_vaapi`：用 `-vaapi_device /dev/dri/renderD128 -vf 'format=nv12,hwupload' -c:v h264_vaapi`
   跑 10 秒 4K 片段，计时并与 AMF 的 23.5s 对比。
2. AMF usage：固定素材，分别用 `-usage transcoding` / `-usage lowlatency` / `-quality speed`
   跑同样片段计时，比较速度与画质（QP 保持一致）。
3. Vulkan：如果将来 ffmpeg 或 RADV 升级后 `h264_vulkan` 可用，再跑同样基准。

## 相关代码

- `packages/core/src/steps/utils/mod.rs` 的 `select_h264_encoder()` —— 当前按平台候选实测选编码器。
- `packages/core/src/steps/mix_video/mod.rs` 的 `RENDER_TIMEOUT_MS` / `render_filter()` —— 渲染超时与降分辨率。
