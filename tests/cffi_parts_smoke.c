/*
 * tests/cffi_parts_smoke.c
 *
 * C consumer of zimru's split-archive, file-descriptor and positional-read
 * entry points. Driven by tests/cffi_smoke.rs, which builds a ZIM holding
 * an uncompressed item "raw" (body contains "ZIMRU-RAW"), splits it into
 * parts named <stem>.zimaa, <stem>.zimab, ... and runs this program.
 *
 * Argv:
 *   argv[1]     = path to the unsplit ZIM
 *   argv[2..]   = the part paths, in order
 */

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "zimru.h"

#define DIE(...) do { fprintf(stderr, "cffi_parts_smoke: " __VA_ARGS__); fputc('\n', stderr); exit(1); } while (0)
#define MSG(err) ((err) ? zimru_error_message(err) : "?")

/* Read "raw" through the archive and return its bytes (malloc'd). */
static uint8_t *read_raw(zimru_archive_t *a, size_t *len, zimru_part_direct_access_t *da) {
    zimru_error_t *err = NULL;
    zimru_entry_t *e = zimru_archive_get_entry_by_path(a, "raw", &err);
    if (!e) DIE("get_entry_by_path(raw): %s", MSG(err));
    zimru_item_t *it = zimru_entry_get_item(e, true, &err);
    if (!it) DIE("get_item: %s", MSG(err));
    zimru_blob_t *b = zimru_item_get_data(it, &err);
    if (!b) DIE("get_data: %s", MSG(err));
    *len = zimru_blob_size(b);
    uint8_t *copy = malloc(*len);
    memcpy(copy, zimru_blob_data(b), *len);
    if (!memmem(copy, *len, "ZIMRU-RAW", 9)) DIE("marker missing");
    zimru_item_direct_access_part(it, da);
    zimru_blob_free(b);
    zimru_item_free(it);
    zimru_entry_free(e);
    return copy;
}

/* Every way of opening must agree with the unsplit archive. */
static void check_archive(const char *label, zimru_archive_t *a, uint32_t parts,
                          uint32_t backend, const uint8_t *want, size_t want_len,
                          uint64_t total) {
    zimru_error_t *err = NULL;
    if (!a) DIE("%s: open failed", label);
    if (zimru_archive_part_count(a) != parts) DIE("%s: part_count", label);
    if (zimru_archive_is_multipart(a) != (parts > 1)) DIE("%s: is_multipart", label);
    if (zimru_archive_backend(a) != backend) DIE("%s: backend", label);
    if (zimru_archive_filesize(a) != total) DIE("%s: filesize", label);
    uint64_t sum = 0;
    for (uint32_t i = 0; i < parts; i++) sum += zimru_archive_part_size(a, i);
    if (sum != total) DIE("%s: part sizes do not add up", label);
    if (zimru_archive_part_size(a, parts) != 0) DIE("%s: part_size out of range", label);
    if (!zimru_archive_check(a, &err)) DIE("%s: checksum: %s", label, MSG(err));

    size_t len = 0;
    zimru_part_direct_access_t da;
    uint8_t *got = read_raw(a, &len, &da);
    if (len != want_len || memcmp(got, want, len) != 0) DIE("%s: raw bytes differ", label);

    /* The single-file direct-access form never claims a split archive. */
    if (da.is_direct) {
        if (da.size != len) DIE("%s: direct size", label);
        int fd = zimru_archive_part_dup_fd(a, da.part_index, &err);
        if (fd < 0) DIE("%s: dup_fd: %s", label, MSG(err));
        uint8_t *buf = malloc(len);
        if (pread(fd, buf, len, (off_t)da.part_offset) != (ssize_t)len) DIE("%s: pread", label);
        if (memcmp(buf, want, len) != 0) DIE("%s: direct bytes differ", label);
        free(buf);
        close(fd);
    } else {
        fprintf(stderr, "%s: raw straddles parts (not direct)\n", label);
    }
    if (zimru_archive_part_dup_fd(a, parts, &err) != -1 || !err) DIE("%s: dup_fd out of range", label);
    zimru_error_free(err);
    free(got);
}

int main(int argc, char **argv) {
    if (argc < 3) DIE("usage: %s <zim> <part>...", argv[0]);
    const char *zim = argv[1];
    const char **parts = (const char **)&argv[2];
    uint32_t n = (uint32_t)(argc - 2);
    zimru_error_t *err = NULL;

    zimru_archive_t *whole = zimru_archive_open_with_backend(zim, zimru_backend_t_Pread, &err);
    if (!whole) DIE("open whole: %s", MSG(err));
    uint64_t total = zimru_archive_filesize(whole);
    size_t want_len = 0;
    zimru_part_direct_access_t da;
    uint8_t *want = read_raw(whole, &want_len, &da);
    if (!da.is_direct || da.part_index != 0) DIE("raw must be direct in the unsplit archive");
    check_archive("whole", whole, 1, zimru_backend_t_Pread, want, want_len, total);
    zimru_archive_close(whole);

    for (uint32_t backend = zimru_backend_t_Mmap; backend <= zimru_backend_t_Pread; backend++) {
        /* Explicit part list. */
        zimru_archive_t *a = zimru_archive_open_parts(parts, n, backend, &err);
        if (!a) DIE("open_parts: %s", MSG(err));
        check_archive("open_parts", a, n, backend, want, want_len, total);
        zimru_archive_close(a);

        /* Discovery from the first part. */
        a = zimru_archive_open_with_backend(parts[0], backend, &err);
        if (!a) DIE("open .zimaa: %s", MSG(err));
        check_archive("discover", a, n, backend, want, want_len, total);
        zimru_archive_close(a);

        /* Descriptors: the caller closes its own right after the call. */
        int *fds = malloc(n * sizeof(int));
        for (uint32_t i = 0; i < n; i++) {
            fds[i] = open(parts[i], O_RDONLY | O_CLOEXEC);
            if (fds[i] < 0) DIE("open(2) %s", parts[i]);
        }
        a = zimru_archive_open_fds(fds, n, backend, &err);
        if (!a) DIE("open_fds: %s", MSG(err));
        for (uint32_t i = 0; i < n; i++) close(fds[i]);
        /* Reuse the freed numbers for something else entirely. */
        for (uint32_t i = 0; i < n; i++) fds[i] = open("/dev/null", O_RDONLY);
        check_archive("open_fds", a, n, backend, want, want_len, total);
        for (uint32_t i = 0; i < n; i++) close(fds[i]);
        free(fds);
        zimru_archive_close(a);
    }

    /* Argument errors come back as errors, never crashes. */
    err = NULL;
    if (zimru_archive_open_with_backend(zim, 7, &err) || !err) DIE("bad backend accepted");
    zimru_error_free(err);
    err = NULL;
    if (zimru_archive_open_parts(parts, 0, zimru_backend_t_Pread, &err) || !err) DIE("zero parts accepted");
    zimru_error_free(err);
    err = NULL;
    if (zimru_archive_open_parts(NULL, 2, zimru_backend_t_Pread, &err) || !err) DIE("NULL parts accepted");
    zimru_error_free(err);
    err = NULL;
    int bad[1] = {-1};
    if (zimru_archive_open_fds(bad, 1, zimru_backend_t_Pread, &err) || !err) DIE("negative fd accepted");
    zimru_error_free(err);

    free(want);
    fprintf(stderr, "cffi_parts_smoke: ok (%u parts)\n", n);
    return 0;
}
