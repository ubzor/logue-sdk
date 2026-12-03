// wavimport.cc — "Import Wave" tab backend (web-simulator only).
//
// Parses an uploaded .wav file (RIFF/WAVE) and extracts a SINGLE waveform
// frame as normalized float samples in [-1, +1]. The "Import Wave" tab
// (websim/app) sends the raw file bytes into wasm linear memory and calls
// parseWavFrameImpl(data, len, out, outCap) through the raw wasm export —
// NOT through embind (same toolchain limitation as setWteDocumentImpl in
// wasm.cc: embind's by-value byte/vector converters are dropped at finalize).
//
// Supported formats: PCM 8-bit, PCM 16-bit, IEEE float 32-bit (WAVE_FORMAT
// 1 / 3). Multi-channel input is downmixed to mono (average of channels).
// The resulting sample count is ALWAYS EVEN (an odd trailing sample is
// dropped) and must fall in [2, outCap].
//
// Return value: on success the number of samples written to `out` (> 0);
// on failure a negative error code:
//   -1  not a RIFF/WAVE file (bad magic or truncated header)
//   -2  no (valid) 'fmt ' chunk
//   -3  unsupported audio format (not PCM 8/16 or float 32, or 0 channels)
//   -4  no 'data' chunk
//   -5  sample count out of range (< 2 or > outCap)
//
// After a successful parse, getWavFrameRate() / getWavFrameChannels()
// report the source file's sample rate and channel count (for the tab's
// info badges). They are plain statics written/read on the main thread
// only — the parser and the getters are called synchronously back to back
// by the UI, so no synchronization is needed (and the audio thread never
// touches them).

#include <emscripten.h>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace {

// WAV is little-endian on all real hardware; decode explicitly so the parser
// is endian-correct regardless of where it is built.
inline uint16_t rd16(const uint8_t *p)
{
  return static_cast<uint16_t>(p[0] | (p[1] << 8));
}

inline uint32_t rd32(const uint8_t *p)
{
  return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
         (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

enum {
  WAV_OK = 0,
  WAV_ERR_RIFF = -1,
  WAV_ERR_FMT = -2,
  WAV_ERR_FORMAT = -3,
  WAV_ERR_DATA = -4,
  WAV_ERR_RANGE = -5,
};

struct WavDesc
{
  uint16_t format;    // WAVE_FORMAT_PCM = 1, WAVE_FORMAT_IEEE_FLOAT = 3
  uint16_t channels;
  uint32_t rate;
  uint16_t bits;      // bits per sample
  const uint8_t *data;
  size_t dataLen;
};

// Walks the RIFF chunk list from offset 12, so extra chunks (e.g. 'smpl' in
// the Roikat wavetable exports) are skipped correctly. Returns WAV_OK or one
// of the negative error codes.
int parseHeader(const uint8_t *d, size_t len, WavDesc &out)
{
  if (len < 12)
    return WAV_ERR_RIFF;
  if (memcmp(d, "RIFF", 4) != 0 || memcmp(d + 8, "WAVE", 4) != 0)
    return WAV_ERR_RIFF;

  bool haveFmt = false;
  bool haveData = false;
  size_t off = 12;
  while (off + 8 <= len)
  {
    const uint32_t sz = rd32(d + off + 4);
    const uint8_t *body = d + off + 8;
    const size_t avail = len - (off + 8);
    if (memcmp(d + off, "fmt ", 4) == 0 && sz >= 16)
    {
      // fmt chunk: audioFormat(2) channels(2) sampleRate(4) byteRate(4)
      // blockAlign(2) bitsPerSample(2) ...
      out.format = rd16(body);
      out.channels = rd16(body + 2);
      out.rate = rd32(body + 4);
      out.bits = rd16(body + 14);
      haveFmt = true;
    }
    else if (memcmp(d + off, "data", 4) == 0)
    {
      // Trust the chunk size but never run past the actual buffer end (a
      // lying size field must not make us read OOB).
      out.data = body;
      out.dataLen = sz < avail ? sz : static_cast<uint32_t>(avail);
      haveData = true;
    }
    // Chunks are word-aligned: an odd chunk size pads one byte.
    off += 8 + sz + (sz & 1);
  }

  if (!haveFmt)
    return WAV_ERR_FMT;
  if (!haveData)
    return WAV_ERR_DATA;
  return WAV_OK;
}

// Info reported to the UI after a successful parse (main thread only).
uint32_t wavFrameRate = 0;
uint16_t wavFrameChannels = 0;

} // namespace

extern "C" EMSCRIPTEN_KEEPALIVE int parseWavFrameImpl(const uint8_t *data, size_t len,
                                                      float *out, int outCap)
{
  if (!data || !out || outCap < 2)
    return WAV_ERR_RANGE;

  WavDesc d;
  std::memset(&d, 0, sizeof(d));
  const int hErr = parseHeader(data, len, d);
  if (hErr != WAV_OK)
    return hErr;

  int bytesPerSample = 0;
  bool isFloat = false;
  if (d.format == 1 && d.bits == 16)
  {
    bytesPerSample = 2;
  }
  else if (d.format == 1 && d.bits == 8)
  {
    bytesPerSample = 1;
  }
  else if (d.format == 3 && d.bits == 32)
  {
    bytesPerSample = 4;
    isFloat = true;
  }
  else
  {
    return WAV_ERR_FORMAT; // includes 24-bit PCM (unsupported on purpose)
  }
  if (d.channels == 0)
    return WAV_ERR_FORMAT;

  size_t n = d.dataLen / static_cast<size_t>(bytesPerSample * d.channels);

  // The frame's sample count must be EVEN (the engine consumes frames in
  // pairs); an odd trailing sample is dropped.
  if (n & 1)
    n--;

  if (n < 2 || n > static_cast<size_t>(outCap))
    return WAV_ERR_RANGE;

  for (size_t i = 0; i < n; ++i)
  {
    float v = 0.f;
    for (uint16_t c = 0; c < d.channels; ++c)
    {
      const uint8_t *p = d.data + (i * d.channels + c) * bytesPerSample;
      if (isFloat)
      {
        // wasm is little-endian: the LE-decoded bits ARE the float bits.
        float f;
        const uint32_t bits = rd32(p);
        std::memcpy(&f, &bits, sizeof(f));
        v += f;
      }
      else if (d.bits == 16)
      {
        v += static_cast<float>(static_cast<int16_t>(rd16(p))) / 32768.0f;
      }
      else // 8-bit unsigned, center 128
      {
        v += (static_cast<float>(p[0]) - 128.0f) / 128.0f;
      }
    }
    v /= static_cast<float>(d.channels); // downmix
    if (v > 1.f)
      v = 1.f;
    else if (v < -1.f)
      v = -1.f;
    out[i] = v;
  }

  wavFrameRate = d.rate;
  wavFrameChannels = d.channels;
  return static_cast<int>(n);
}

extern "C" EMSCRIPTEN_KEEPALIVE uint32_t getWavFrameRate()
{
  return wavFrameRate;
}

extern "C" EMSCRIPTEN_KEEPALIVE uint16_t getWavFrameChannels()
{
  return wavFrameChannels;
}
