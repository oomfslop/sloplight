// Functions that run on NVIDIA GPUs, compiled to a fat binary by build.rs

struct viewport_t {
  int width;
  int height;
  int offset_x;
  int offset_y;
};

struct color_t {
  float4 y;
  float4 u;
  float4 v;
};

static __device__ float dot_color(float4 row, float4 bgra) {
  return bgra.z * row.x + bgra.y * row.y + bgra.x * row.z + row.w;
}

extern "C" __global__ void convert_to_nv12(cudaTextureObject_t image, unsigned char *y_plane, unsigned char *uv_plane, unsigned y_pitch, unsigned uv_pitch, float scale, viewport_t viewport, color_t color) {
  int column = (threadIdx.x + blockDim.x * blockIdx.x) * 2;
  int row = (threadIdx.y + blockDim.y * blockIdx.y) * 2;
  if (column >= viewport.width || row >= viewport.height) {
    return;
  }
  const float x = column * scale;
  const float y = row * scale;
  column += viewport.offset_x;
  row += viewport.offset_y;
  unsigned char *y_top = y_plane + column + row * y_pitch;
  unsigned char *y_bottom = y_top + y_pitch;
  unsigned char *uv = uv_plane + column + row / 2 * uv_pitch;

  const float4 left_top = tex2D<float4>(image, x, y);
  const float4 right_top = tex2D<float4>(image, x + scale, y);
  const float4 left_bottom = tex2D<float4>(image, x, y + scale);
  const float4 right_bottom = tex2D<float4>(image, x + scale, y + scale);

  uv[0] = (dot_color(color.u, left_top) * 256.0f + dot_color(color.u, left_bottom) * 256.0f + dot_color(color.u, right_top) * 256.0f + dot_color(color.u, right_bottom) * 256.0f) * 0.25f;
  uv[1] = (dot_color(color.v, left_top) * 256.0f + dot_color(color.v, left_bottom) * 256.0f + dot_color(color.v, right_top) * 256.0f + dot_color(color.v, right_bottom) * 256.0f) * 0.25f;
  // 245.0f is a magic number to ensure slight changes in luminosity are more visible
  y_top[0] = dot_color(color.y, left_top) * 245.0f;
  y_top[1] = dot_color(color.y, right_top) * 245.0f;
  y_bottom[0] = dot_color(color.y, left_bottom) * 245.0f;
  y_bottom[1] = dot_color(color.y, right_bottom) * 245.0f;
}

extern "C" __global__ void map_peak(unsigned char *pixels, unsigned pitch, unsigned width, unsigned height, const unsigned *lut) {
  const unsigned x = blockIdx.x * blockDim.x + threadIdx.x;
  const unsigned y = blockIdx.y * blockDim.y + threadIdx.y;
  if (x < width && y < height) {
    unsigned &pixel = reinterpret_cast<unsigned *>(pixels + y * pitch)[x];
    const unsigned value = pixel;
    pixel = (value & 0xc0000000u) | lut[value & 1023u] | (lut[(value >> 10) & 1023u] << 10) | (lut[(value >> 20) & 1023u] << 20);
  }
}
