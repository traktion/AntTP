# Archives & Tarchives

Archives are the primary way to organize and serve multiple files on the Autonomi Network. AntTP supports both standard public archives and the more efficient Tarchive format.

## Public Archives

A public archive is a collection of files uploaded to the network that can be browsed by their original filenames.

### Uploading an Archive
To upload a directory as an archive using the `ant` CLI:
```bash
ant file upload --public /path/to/your/directory
```
The CLI will return an "At address" which is the XOR address of your archive.

### Accessing an Archive
Once uploaded, you can access the files via AntTP:
- **Direct Link:** `http://localhost:18888/[ARCHIVE_ADDRESS]/[FILENAME]`
- **Via Proxy:** `http://[ARCHIVE_ADDRESS]/[FILENAME]`

If you access the archive address directly (with a trailing slash), AntTP will generate a file listing.

### Uploading via REST API

You can also create or update public archives using the AntTP REST API. This supports `multipart/form-data` and allows you to specify a `target_path` for each file to organize them into folders.

**Endpoint:** `POST /anttp-0/multipart/public_archive`

**Body:**
- `files`: One or more files to upload.
- `target_path`: (Optional) The directory path within the archive where the corresponding file should be placed (e.g., `images/vacation`). If omitted or empty, the file is placed in the root.

---

## Tarchives

The Tarchive format is optimized for handling many small files (less than 4 MB). It combines multiple files into a single `.tar` file with an index appended at the end, allowing for faster sequential access and chronological ordering.

### Creating a Tarchive
You can use [Tarindexer](https://github.com/devsnd/tarindexer) to generate the required index.

1.  **Create the tar:**
    ```bash
    tar -cf archive.tar file1 file2 file3
    ```
2.  **Generate the index:**
    ```bash
    tarindexer.py -i archive.tar archive.tar.idx
    ```
3.  **Append the index to the tar:**
    ```bash
    tar -rf archive.tar archive.tar.idx
    ```
4.  **Upload the tarchive:**
    ```bash
    ant file upload -p archive.tar
    ```

### Appending to a Tarchive
Tarchives support appending new files while maintaining their chronological sequence.

1.  **Append new files:**
    ```bash
    tar -rf archive.tar new_file.txt
    ```
2.  **Regenerate and append the index:**
    ```bash
    tarindexer.py -i archive.tar archive.tar.idx
    tar -rf archive.tar archive.tar.idx
    ```
3.  **Upload the updated tarchive:**
    ```bash
    ant file upload --public archive.tar
    ```

AntTP transparently handles the retrieval of individual files from within a Tarchive.

### How AntTP finds the index
`archive.tar.idx` must be the last entry in the tar, followed only by the tar end-of-archive blocks and any padding to the record size (as written by `tar` or `tar -rf`). AntTP scans backwards from the end of the tar, a whole chunk at a time, for a valid tar header named `archive.tar.idx` whose data ends where the tar data ends. This means:
- The index can be any size (up to 64 MB), so large tarchives are detected.
- When a tarchive has been appended to, earlier `archive.tar.idx` entries are ignored and the latest one is used.
- If the last entry is not an `archive.tar.idx`, the data is served as a plain tar file.

---
[<< Previous](configuration.md) | [Up](../README.md) | [Next >>](web_app.md)
