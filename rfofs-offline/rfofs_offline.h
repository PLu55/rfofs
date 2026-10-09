/* C-ABI header for librfofs_offline — see rfofs-offline/src/lib.rs for the
 * canonical doc comments.
 *
 * Renders FOFs to a sound file with the same engine and panning as the live
 * rfofs server; needs neither a running server nor JACK. A job is opened
 * with rfofs_offline_open(), fed with rfofs_offline_add_fof() (in any
 * order) and rendered and finished by rfofs_offline_close().
 *
 * A job is not thread-safe: use it from one thread at a time. A null handle
 * is accepted everywhere and treated as an error return rather than
 * crashing.
 */

#ifndef RFOFS_OFFLINE_H
#define RFOFS_OFFLINE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Opaque handle returned by rfofs_offline_open(). */
typedef struct OfflineHandle OfflineHandle;

/* The library's name and version, e.g. "rfofs-offline 0.2.0". Static; do
 * not free. */
const char *rfofs_offline_version(void);

/* Open path for writing (WAV, 32-bit float) and start an offline job.
 * mode is the panning mode in the notation of the server's -m option:
 * "mono", "stereo" or "ambiO<n>D<2|3>[R<0|1>]" (e.g. "ambiO1D3R1");
 * ambisonic output is AmbiX. block_size is the number of frames rendered at
 * a time. Returns NULL on a null or unknown argument, a non-positive
 * sample_rate or block_size, or a file that cannot be opened. */
OfflineHandle *rfofs_offline_open(const char *path,
                                  float sample_rate,
                                  const char *mode,
                                  uint32_t block_size);

/* The number of channels of the job's file; 0 if handle is NULL. */
uint32_t rfofs_offline_channels(OfflineHandle *handle);

/* Add a FOF to the job. Arguments are those of librfofs_client's
 * rfofs_add_fof() without the id; start_sample counts from the start of the
 * file. FOFs may be added in any order; nothing is rendered until
 * rfofs_offline_close(). Returns 0 on success, -1 if handle is NULL. */
int32_t rfofs_offline_add_fof(OfflineHandle *handle,
                              uint64_t start_sample,
                              float f,
                              float gliss,
                              float phi,
                              float amp,
                              float alpha,
                              float beta,
                              float fade_level,
                              float fade_dur,
                              float azm,
                              float elev,
                              float distance);

/* Render the job's FOFs, close the file and release the handle, which must
 * not be used again. The file runs until every FOF has decayed and is at
 * least min_samples frames long (rounded up to a whole block). Returns the
 * number of FOFs dropped because too many start within one block (0 when
 * all were rendered), -1 if handle is NULL, -2 if rendering failed. */
int64_t rfofs_offline_close(OfflineHandle *handle, uint64_t min_samples);

#ifdef __cplusplus
}
#endif

#endif /* RFOFS_OFFLINE_H */
