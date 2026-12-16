/*
 * LibChatBackups C ABI, version 1.
 *
 * Ownership:
 * - LcbDocument and LcbPlan are opaque, owned handles. Release every handle
 *   exactly once with lcb_document_free() or lcb_plan_free().
 * - LcbBytes values returned by this library are allocated by the library and
 *   must be released with lcb_bytes_free(). The one exception is
 *   lcb_last_error_json(), which returns a thread-local borrowed slice that is
 *   valid until the next business call on the same thread and must not be
 *   freed.
 * - Input pointers, including every element of a buffer list, are borrowed only
 *   for the duration of the call.
 *
 * Errors:
 * - Every fallible function returns LcbStatus: 0 on success, 1 on failure.
 * - On failure all output parameters are initialized to empty values (null
 *   pointer, length 0, null handle) and the error is available as JSON from
 *   lcb_last_error_json(): {"code": "...", "message": "...", "diagnostics": []}.
 *
 * Wire JSON (UTF-8):
 * - input:      {"path": "..."} | {"name": "...", "buffer_index": N}
 *               | {"files": [{"name": "...", "buffer_index": N}, ...]}
 * - output:     {"path": "...", "force": false} | null   (null returns bytes)
 * - options:    ParseOptions  {"format": ..., "password": ...}
 *               WriteOptions  {"format": ..., "legacy": ..., "strict": ...,
 *                              "exclude_credentials": ..., "allow_plaintext": ...,
 *                              "password": ..., "encryption": ...}
 *               An empty LcbBytes means defaults for parse options only; write
 *               options are required and need a format.
 * - kind/id:    JSON strings, e.g. "conversation".
 * - edits:      [{"op": "put", "entity": {"kind": ..., "id": ..., "data": {...}}},
 *                {"op": "remove", "kind": ..., "id": ...},
 *                {"op": "replace_asset", "id": ..., "buffer_index": N}]
 *
 * Byte-bearing input uses the buffer list; JSON refers to entries by
 * buffer_index.
 */
#ifndef LIBCHATBACKUPS_H
#define LIBCHATBACKUPS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LcbDocument LcbDocument;
typedef struct LcbPlan LcbPlan;

typedef struct {
  uint8_t *ptr;
  size_t len;
} LcbBytes;

typedef int32_t LcbStatus;

#define LCB_STATUS_OK ((LcbStatus)0)
#define LCB_STATUS_ERROR ((LcbStatus)1)

/* Return 1. */
uint32_t lcb_abi_version(void);

/* JSON array of registered formats with their capabilities. */
LcbStatus lcb_formats(LcbBytes *out_json);

/* JSON array of format candidate detections. */
LcbStatus lcb_detect(LcbBytes input_json, const LcbBytes *buffers,
                     size_t count, LcbBytes *out_json);

/* Parse input into an owned document; out_json is
 * {"format": "...", "diagnostics": [...]}. */
LcbStatus lcb_parse(LcbBytes input_json, const LcbBytes *buffers, size_t count,
                    LcbBytes options_json, LcbDocument **out_doc,
                    LcbBytes *out_json);

/* Freeze a write plan, optionally merging into an existing target document
 * (base may be null); out_json is
 * {"format": "...", "counts": {...}, "diagnostics": [...]}. */
LcbStatus lcb_prepare(const LcbDocument *doc, const LcbDocument *base,
                      LcbBytes options_json, LcbPlan **out_plan,
                      LcbBytes *out_json);

/* Render a plan to bytes (output_json null) or publish to a path. The JSON is
 * {"path": ... , "counts": {...}, "diagnostics": [...]}; out_bytes is empty
 * when a path is written. */
LcbStatus lcb_write(const LcbPlan *plan, LcbBytes output_json,
                    LcbBytes *out_bytes, LcbBytes *out_json);

/* Parse, prepare and write in one call. base may be null. Same outputs as
 * lcb_write. */
LcbStatus lcb_convert(LcbBytes input_json, const LcbBytes *buffers,
                      size_t count, LcbBytes parse_options_json,
                      const LcbDocument *base, LcbBytes write_options_json,
                      LcbBytes output_json, LcbBytes *out_bytes,
                      LcbBytes *out_json);

/* JSON array of entities of one kind, source-ordered, paged by offset/limit. */
LcbStatus lcb_list(const LcbDocument *doc, LcbBytes kind_json, size_t offset,
                   size_t limit, LcbBytes *out_json);

/* JSON entity for one kind and ID. */
LcbStatus lcb_get(const LcbDocument *doc, LcbBytes kind_json, LcbBytes id_json,
                  LcbBytes *out_json);

/* Raw asset bytes for [offset, offset + length); out_bytes is empty when the
 * range is past the end. */
LcbStatus lcb_read_asset(const LcbDocument *doc, LcbBytes id_json,
                         uint64_t offset, size_t length, LcbBytes *out_bytes);

/* Apply one atomic batch of edits; the whole batch rolls back on failure. */
LcbStatus lcb_apply(LcbDocument *doc, LcbBytes edits_json,
                    const LcbBytes *buffers, size_t count);

/* Release an owned document handle. Passing null is a no-op. */
void lcb_document_free(LcbDocument *doc);

/* Release an owned plan handle. Passing null is a no-op. */
void lcb_plan_free(LcbPlan *plan);

/* Release library-allocated bytes. Passing {NULL, 0} is a no-op. */
void lcb_bytes_free(LcbBytes bytes);

/* Last failure as JSON on this thread: {"code","message","diagnostics"}.
 * Borrowed; valid until the next business call on the same thread. */
LcbBytes lcb_last_error_json(void);

#ifdef __cplusplus
}
#endif

#endif /* LIBCHATBACKUPS_H */
