# Archives

Archives are used to group multiple files together on the Autonomi Network, allowing them to be retrieved by name.

An archive is a standard tar file, uploaded as public data, with an `archive.tar.idx` index as the last entry. The index has one line per file: `path offset size xorname signature document`, where `document` is the address of the signer's [identity document](identity.md), if they have one. Combining many small files into one upload needs fewer chunks, and the index lets AntTP fetch individual files by byte range. See [Archives](../archive.md) for details of the format.

## Data Flow

### Create Archive
Files are uploaded as `multipart/form-data`. AntTP builds a tar file from them, appends a signed index, then uploads the tar as public data.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Autonomi

    Client->>AntTP: POST v1.rest.api/multipart/archives
    AntTP->>AntTP: Build tar from files
    AntTP->>AntTP: Generate and append archive.tar.idx
    AntTP->>Autonomi: Store tar as public data
    Autonomi-->>AntTP: Archive Address
    AntTP-->>Client: Upload (address)
```

### Retrieve from Archive
Retrieving a file from an archive requires fetching the index first.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache
    participant Autonomi

    Client->>AntTP: GET /[ARCHIVE_ADDRESS]/file.txt
    AntTP->>Cache: Check Index Cache
    alt Index Not Cached
        AntTP->>Autonomi: Retrieve last chunk(s) of tar
        Autonomi-->>AntTP: archive.tar.idx
        AntTP->>Cache: Cache Index
    end
    AntTP->>AntTP: Lookup offset and size for 'file.txt'
    AntTP->>Client: Stream File Data (byte range of tar)
```

## API Endpoints

### REST API
*   `POST v1.rest.api/multipart/archives`: Create a new archive.
*   `POST v1.rest.api/multipart/archives/{path}`: Create a new archive, with all files under `path`.
*   `PUT v1.rest.api/multipart/archives/{address}`: Add files to an existing archive.
*   `PUT v1.rest.api/multipart/archives/{address}/{path}`: Add files to an existing archive, under `path`.
*   `GET v1.rest.api/archives/{address}`: List the root of an archive.
*   `GET v1.rest.api/archives/{address}/{path}`: Get a file (base64 content) or list a directory in an archive.
*   `DELETE v1.rest.api/archives/{address}/{path}`: Remove a file or directory from an archive.
*   `POST v1.rest.api/archives/{address}`: Push a staged archive (from the local cache) to the network.

### MCP Tools
*   `create_archive`: Creates a new archive.
*   `update_archive`: Adds files to an existing archive.
*   `truncate_archive`: Removes a file or directory from an archive.
*   `get_archive`: Gets a file from an archive.
*   `list_archive`: Lists files and directories in an archive.
*   `push_archive`: Pushes a staged archive to the network.

### gRPC API (`ArchiveService`)
*   `CreateArchive`, `UpdateArchive`, `TruncateArchive`, `GetArchive`, `ListArchive`, `PushArchive`.

---
[<< Previous](pointers.md) | [Up](../../README.md) | [Next >>](pnr.md)
