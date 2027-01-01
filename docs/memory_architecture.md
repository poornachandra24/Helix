# Memory

Helix stores notes about a project on your machine and adds related ones to your request. Notes can be outdated, and the model is told so. If you use a hosted model, these notes are sent to it with your message.

`--no-memory` turns memory off. `/memory <query>` searches it, `/forget` removes the last exchange, and `/memory --clear` deletes everything.

## What is stored

- **Requests and answers** of successful turns
- **Summaries** that the model writes when you quit or use `/clear`, also saved as files in `<state_dir>/memory/sessions/`

Known credential formats are masked in summaries, but not in stored requests and answers. Notes of one project are not shown in another.

A summary can leave things out or be wrong, so check important facts against the code. Put rules that must always apply in `AGENTS.md`.

## Storage

- `memory_meta.db`: a SQLite database with the text and a full-text index
- `memory_index.tvim`: a vector index ([turbovec](https://github.com/RyanCodrai/turbovec)) with 4 bits per dimension

Embeddings come from `BAAI/bge-small-en-v1.5` (384 dimensions), which runs on your machine with ONNX Runtime. It is downloaded once (128 MB). If it is not available, search uses keywords only. This is always the case on Intel Macs, because ONNX Runtime has no prebuilt library for them.

## Search

Helix searches by keyword (BM25) and by meaning (cosine similarity) and combines the two lists by rank (Reciprocal Rank Fusion). Keywords find exact names such as functions and error codes. Up to five notes are added to the request.

```mermaid
graph TD
    subgraph Search Phase
        QueryInput[User Query] --> EmbedModel[fastembed: BAAI/bge-small-en-v1.5]
        EmbedModel --> QueryVec[Query Vector: 384 dimensions]
        
        Workspace[Active Workspace Path] --> SQLiteMeta[SQLite metadata]
        SQLiteMeta --> sqlite_ids[Find metadata IDs for workspace]
        sqlite_ids --> AllowlistCheck[Filter out non-indexed IDs]
        AllowlistCheck --> ActiveAllowlist[Active Allowlist]
        
        QueryVec & ActiveAllowlist --> SIMDSearch[turbovec: search_with_allowlist]
        SIMDSearch --> RawMatches[Top matches & scores]
        RawMatches --> QuerySQLite[Lookup matching text snippets in SQLite]
        QuerySQLite --> Matches[Return MemoryMatches]
    end

    subgraph Insertion Phase
        NewText[New Text Snippet] --> InsertSQLite[Insert metadata row in SQLite]
        InsertSQLite --> NewID[Retrieve generated row ID]
        NewID -.->|at the next search| EmbedModelInsert[fastembed: BAAI/bge-small-en-v1.5]
        EmbedModelInsert --> Vector[384 float vector]
        Vector & NewID --> AddIndex[turbovec: add_with_ids]
        AddIndex --> Persist[Serialize index to .tvim]
    end
```

New notes are saved without the model and get their vector at the next search.

## Memory use

Measured on Linux x86_64 with the release build of 0.7.0:

| Situation | Memory |
|---|---|
| At the prompt | 59 MB |
| After the first turn in a new project | 61 MB |
| While the embedding model is loaded | 224 MB |
| Two minutes after its last use | 89 MB |
| With `HELIX_NO_MEMORY=1` | 59 MB |

While the model loads, memory use peaks at about 255 to 265 MB. Use `--no-memory` in containers with a 256 MB limit.

- The model is loaded in the background when needed and removed after two idle minutes.
- The embeddings of the last 512 texts are cached.
- A vector takes about 200 bytes, so 100,000 notes need about 20 MB.
- All projects share one copy of the model in `<data_dir>/models`. Set `FASTEMBED_CACHE_DIR` or `HF_HOME` to change the location. Versions before 0.7.0 stored a copy in `.fastembed_cache` in each project; you can delete those.

To measure it yourself on Linux:

```bash
grep -E "VmRSS|VmHWM" /proc/$(pgrep -x helix)/status
```
