#ifndef ODM_PACMAN_H
#define ODM_PACMAN_H

/* C ABI for calling ODM from libalpm (pacman). */

#define ODM_PACMAN_FAILED 0
#define ODM_PACMAN_DOWNLOADED 1
#define ODM_PACMAN_NOT_MODIFIED 2

typedef void (*odm_progress_cb)(int file_index, const char *url, int state,
                                long long bytes_done, long long total_size,
                                int connections, void *ctx);
typedef void (*odm_log_cb)(const char *level, const char *msg, void *ctx);
typedef void (*odm_complete_cb)(int file_index, int status,
                                long long bytes_done, long long total_size,
                                int http_status, long long remote_mtime,
                                const char *source_url, const char *effective_url,
                                const char *error,
                                void *ctx);
typedef int (*odm_cancel_cb)(void *ctx);

typedef struct {
    const char *url;
    const char *filename;        /* basename, written inside dir */
    const char *const *mirrors;  /* ordered failover servers, may be NULL */
    int mirror_count;
    long long expected_size;     /* exact size, 0 if unknown */
    long long max_size;          /* hard upper bound, 0 for no limit */
    long long if_modified_since; /* UNIX seconds, 0 for unconditional */
    int allow_resume;
    int optional;
} odm_pacman_file;

/* Returns 0 if a required file was downloaded, 1 if there was nothing to do
 * and no required error, -1 if a required file failed. results[i] uses the
 * ODM_PACMAN_* statuses above. All C callbacks run on the caller's thread. */
int odm_pacman_download(const odm_pacman_file *files, int nfiles,
                        const char *dir,
                        int connections,
                        long long chunk_size,
                        int slots,
                        const char *user_agent,
                        odm_progress_cb progress_cb,
                        odm_log_cb log_cb,
                        odm_complete_cb complete_cb,
                        odm_cancel_cb cancel_cb,
                        int disable_timeout,
                        void *ctx,
                        int *results);

#endif /* ODM_PACMAN_H */
