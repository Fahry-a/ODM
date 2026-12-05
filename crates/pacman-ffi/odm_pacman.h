#ifndef ODM_PACMAN_H
#define ODM_PACMAN_H

/* C ABI for calling ODM from libalpm (pacman). */

typedef void (*odm_progress_cb)(const char *url, const char *filename, int state,
                                long long bytes_done, long long total_size,
                                int connections, void *ctx);
typedef void (*odm_log_cb)(const char *level, const char *msg, void *ctx);

typedef struct {
    const char *url;
    const char *filename;        /* basename, written inside dir */
    const char *const *mirrors;  /* may be NULL */
    int mirror_count;
} odm_pacman_file;

/* Returns 0 if every file was downloaded, 1 if there was nothing to do and no
 * error, -1 on error. results[i] is 1 on success, 0 on failure. */
int odm_pacman_download(const odm_pacman_file *files, int nfiles,
                        const char *dir,
                        int connections,       /* -c */
                        long long chunk_size,  /* -s, bytes */
                        int slots,             /* -j */
                        const char *user_agent,
                        odm_progress_cb progress_cb,
                        odm_log_cb log_cb,
                        void *ctx,
                        int *results);

#endif /* ODM_PACMAN_H */
