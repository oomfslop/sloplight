#!/usr/bin/env bash
# Generates src/video/ffmpeg/sys.rs and linux.rs with bindgen (0.72 or newer). build.rs compares
# their layouts and constants with the headers of the FFmpeg the server is built with.
# The headers of Vulkan and VA-API have to be in the include path.
# Usage: crates/server/scripts/generate-ffmpeg-bindings.sh <FFmpeg folder with include/>
set -euo pipefail
OUTPUT="$(dirname "$0")/../src/video/ffmpeg/sys.rs"
HEADERS="$(mktemp -d "${TMPDIR:-/tmp}/ffmpeg.XXXXXX")"
trap 'rm -rf "$HEADERS"' EXIT
cat > "$HEADERS/ffmpeg.h" <<'HEADER'
#include <libavcodec/avcodec.h>
#include <libavcodec/cbs_h264.h>
#include <libavcodec/cbs_h265.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>
HEADER
FUNCTIONS=(
  avcodec_{alloc_context3,find_encoder_by_name,free_context,open2,receive_packet,send_frame}
  av_buffer_{create,ref,unref}
  av_{content_light_metadata,mastering_display_metadata}_create_side_data
  av_dict_{free,set,set_int}
  av_frame_{alloc,free,get_buffer,get_side_data,make_writable}
  av_hwdevice_ctx_{alloc,create,create_derived,init}
  av_hwframe_{ctx_alloc,ctx_init,get_buffer,map,transfer_data}
  av_image_fill_black
  av_opt_set_dict
  av_packet_{alloc,free}
  av_pix_fmt_{count_planes,desc_get}
  av_strerror
  ff_cbs_{close,fragment_free,init,insert_unit_content,read_packet,write_fragment_data}
  sws_{alloc_context,freeContext,getCoefficients,init_context,scale_frame,setColorspaceDetails}
)
CONSTANTS=(
  AV_BUFFER_FLAG_READONLY
  AV_CODEC_FLAG_{CLOSED_GOP,LOW_DELAY} AV_CODEC_FLAG2_FAST
  AV_{FRAME,PKT}_FLAG_KEY
  AV_PROFILE_{H264_HIGH,H264_HIGH_444_PREDICTIVE,HEVC_MAIN,HEVC_MAIN_10,HEVC_REXT,AV1_MAIN,AV1_HIGH}
  FF_COMPLIANCE_UNOFFICIAL FF_THREAD_SLICE
  SWS_CS_{BT2020,DEFAULT,ITU601,ITU709,SMPTE170M}
)
VARIANTS=(
  AV_CHANNEL_ORDER_NATIVE
  AV_CODEC_ID_{H264,HEVC,AV1}
  AV_FRAME_DATA_{CONTENT_LIGHT_LEVEL,MASTERING_DISPLAY_METADATA}
  AV_HWDEVICE_TYPE_{AMF,CUDA,D3D11VA,NONE,QSV,VAAPI,VIDEOTOOLBOX,VULKAN}
  AV_HWFRAME_MAP_{OVERWRITE,WRITE}
  AV_PICTURE_TYPE_{I,NONE}
  AV_PIX_FMT_{BGR0,CUDA,D3D11,NONE,NV12,P010LE,QSV,VAAPI,VIDEOTOOLBOX,VULKAN,VUYX,XV30LE,YUV420P,YUV420P10LE,YUV444P,YUV444P10LE}
  AV_SAMPLE_FMT_FLTP
  AVCOL_PRI_{BT2020,BT709,SMPTE170M}
  AVCOL_RANGE_{JPEG,MPEG}
  AVCOL_SPC_{BT2020_NCL,BT709,SMPTE170M}
  AVCOL_TRC_{BT2020_10,BT709,SMPTE170M,SMPTE2084}
  SWS_{ACCURATE_RND,LANCZOS}
)
OPAQUE=(
  AVBuffer AVBufferPool AVChannelCustom AVClass AVCodec AVCodecDescriptor AVCodecInternal AVDictionary AVHWAccel
  RcOverride SwsContext SwsFilter
)
RAW=()
for name in "${OPAQUE[@]}"; do RAW+=(--raw-line "pub enum $name {}"); done
join() { (IFS='|'; echo "$*"); }
bindgen "$HEADERS/ffmpeg.h" \
  --allowlist-function "$(join "${FUNCTIONS[@]}")" \
  --allowlist-var "$(join "${CONSTANTS[@]}")" \
  --allowlist-type 'CodedBitstreamH26[45]Context|AV(Content|Mastering).*Metadata|AVHWDeviceContext|AVHWFramesContext|AVHWFrameTransferDirection|SwsFlags' \
  --blocklist-type "$(join "${OPAQUE[@]}")|AVOption.*|AVProfile|SwsVector" "${RAW[@]}" \
  --default-macro-constant-type signed \
  --no-prepend-enum-name --no-doc-comments --use-core --merge-extern-blocks --rust-edition 2024 --rust-target 1.85 \
  -- -I "$1/include" |
  awk -v keep="^($(join "${VARIANTS[@]}" "${CONSTANTS[@]}"))\$" '
    /^pub const [A-Z][A-Za-z0-9_]*: / { name = $3; sub(/:$/, "", name); if (name !~ keep) next }
    { print }' > "$OUTPUT"
rustfmt --edition 2024 "$OUTPUT"

cat > "$HEADERS/linux.h" <<'HEADER'
#include <ffnvcodec/dynlink_cuda.h>
#include <libavutil/hwcontext_cuda.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/hwcontext_vulkan.h>
HEADER
RAW=(--raw-line 'use super::sys::{AVHWDeviceContext, AVHWFramesContext};')
for name in AllocationCallbacks Device DeviceMemory Format Image ImageLayout ImageTiling Instance PhysicalDevice Semaphore; do
  RAW+=(--raw-line "use ash::vk::$name as Vk$name;")
done
for name in AccessFlag ImageUsageFlag MemoryPropertyFlag QueueFlag; do
  RAW+=(--raw-line "use ash::vk::${name}s as Vk${name}Bits;")
done
RAW+=(
  --raw-line 'use ash::vk::ImageCreateFlags as VkImageCreateFlags;'
  --raw-line 'use ash::vk::PhysicalDeviceFeatures2 as VkPhysicalDeviceFeatures2;'
  --raw-line 'use ash::vk::VideoCodecOperationFlagsKHR as VkVideoCodecOperationFlagBitsKHR;'
  --raw-line 'use ash::vk::PFN_vkGetInstanceProcAddr;'
)
OUTPUT="$(dirname "$0")/../src/video/ffmpeg/linux.rs"
bindgen "$HEADERS/linux.h" \
  --allowlist-type 'AVCUDADeviceContext|AVVAAPIDeviceContext|AVVulkan(Device|Frames)Context|AVVkFrame' \
  --blocklist-type 'Vk.*|PFN_vk.*|AVClass.*|AVHW.*|AVOption.*|AVPixelFormat' "${RAW[@]}" \
  --no-prepend-enum-name --no-doc-comments --use-core --merge-extern-blocks --rust-edition 2024 --rust-target 1.85 \
  -- -I "$1/include" -I "$(dirname "$0")/../../../server/third-party/nv-codec-headers/include" |
  sed 's/VkPhysicalDeviceFeatures2,$/VkPhysicalDeviceFeatures2<'"'"'static>,/; s/VkAllocationCallbacks,$/VkAllocationCallbacks<'"'"'static>,/' > "$OUTPUT"
rustfmt --edition 2024 "$OUTPUT"
