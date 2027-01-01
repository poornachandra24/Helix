# Local Semantic Memory Architecture

Helix stores notes about earlier work on your machine and adds the ones related to your request to the message. Notes can be outdated or irrelevant, and the model is told so. When a hosted model is used, the notes that are added are sent to it like the rest of the message.

---

## 1. Subsystem Components

*   **SQLite Metadata Store & FTS5 BM25 Search**: A local SQL database (`memory_meta.db`) that stores text snippets, associated files, and workspace directories. Uses SQLite's FTS5 extension to perform full-text BM25 search alongside vector queries.
*   **turbovec Quantized Index**: A vector index (`memory_index.tvim`) that stores 4 instead of 32 bits per dimension, about an eighth of the size.
*   **fastembed-rs ONNX Embeddings**: Runs the `BAAI/bge-small-en-v1.5` embedding model (384 dimensions) on your machine with ONNX Runtime. It is downloaded once (128 MB); after that no network is needed. On Intel Macs there is no prebuilt ONNX Runtime, so memory is searched by keyword only.
*   **BM25 Hybrid Retrieval**: Combines semantic embeddings with lexical FTS5 queries using Reciprocal Rank Fusion (RRF).
*   **Post-Mortem Reflective Memory**: When you leave a session, the model writes a summary that is stored for later.
*   **Workspace Filtering & Allowlist**: To isolate workspaces, queries are filtered by mapping workspace row IDs from SQLite directly into `turbovec`'s search allowlist. Notes of one project are not shown in another.

---

## 2. What Is Remembered

Three kinds of knowledge, with different lifetimes:

```mermaid
graph TD
    subgraph Procedural Knowledge
        SC[Failed Tool Call] --> SP[Self-Correction Advice]
        SP --> ToolExec[Sandboxed Tool Execution]
    end

    subgraph Episodic Knowledge
        History[Finished Turns] --> PMR[Summary at the End of a Session]
    end

    subgraph Long-Term Knowledge
        History & PMR --> SQLite[SQLite: Text and Keywords]
        SQLite -->|at the next search| TVec[turbovec Vector Store]
        SQLite & TVec --> Retrieval[Hybrid BM25 + Vector Search]
        Retrieval --> UserMessage[Added to the Next User Message]
    end
```

### 2.1 Procedural Knowledge (Execution & Correction)
Advice after a failed tool call. It lasts for the session.
*   **Self-Correction**: When a tool call fails, an extra model call writes down the current state, the target state and how to close the gap between them.
*   **Grounding**: The advice is added to the conversation, so the following steps can use it. Nothing is written to the workspace.

### 2.2 Episodic Knowledge (Session Summarization)
One summary per session.
*   **Post-Mortem Session Reflection**: When a REPL session ends (or `/clear` is called), one extra model call writes a Markdown summary of the session.
*   **Structured Metadata**: The summary captures goals met, technical decisions made (e.g. implementation details), and outstanding issues to resolve next.

### 2.3 Long-Term Knowledge (Recall & Application)
Summaries and past turns that later sessions can find.
*   **Vectorization & Indexing**: The episodic post-mortem summaries are saved as physical files under `<state_dir>/memory/sessions/` and indexed using `fastembed-rs` embeddings (384 dimensions) into the `turbovec` index and SQLite metadata database.
*   **Hybrid Context Retrieval**: When starting a subsequent session in the same workspace, Helix queries the long-term store using Reciprocal Rank Fusion (RRF) combining semantic vector queries with lexical BM25 search. The retrieved reflection summaries are added to the user's message as notes that may be outdated.

---

## 3. Memory Subsystem Data Flow

The diagram below details the data flow during query search and turn-level storage:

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

---

## 4. Temporal Sequence Diagram

This sequence diagram displays the step-by-step operations executed during a standard user interaction turn in the REPL:

```mermaid
sequenceDiagram
    autonumber
    actor User as User / REPL
    participant Engine as src/core/engine.rs (Engine)
    participant Memory as src/memory/mod.rs (HelixMemoryEngine)
    participant BGE as fastembed-rs (BGE-small-en ONNX)
    participant TVec as turbovec (4-bit TurboQuant Index)
    participant SQLite as SQLite DB (FTS5 BM25 table)
    participant LLM as LLM Provider (Cloud/Local)

    Note over User, LLM: STARTUP / HYBRID RETRIEVAL PHASE
    User->>Engine: Input Query
    activate Engine
    Engine->>Memory: search(query, workspace_path, limit)
    activate Memory
    
    %% Semantic Embeddings
    Memory->>BGE: embed(query)
    BGE-->>Memory: 384-dimensional query vector

    %% Semantic Search Pathway
    Memory->>SQLite: Get SQLite IDs in workspace_path (Workspace Isolation)
    SQLite-->>Memory: Allowed IDs list
    Memory->>TVec: search_with_allowlist(query_vec, allowed_ids)
    Note over TVec: SIMD-accelerated Cosine similarity on 4-bit quantized vectors
    TVec-->>Memory: Semantic Matches (ID + Cosine Score)

    %% Lexical Search Pathway
    Memory->>SQLite: Lexical full-text query (BM25 match)
    SQLite-->>Memory: Lexical Matches (ID + BM25 Score)

    %% RRF Fusion
    Note over Memory: Reciprocal Rank Fusion (RRF) combines & ranks matches
    Memory->>SQLite: Retrieve full text for top RRF ranked IDs
    SQLite-->>Memory: Memory matches content
    Memory-->>Engine: Return Vec<MemoryMatch>
    deactivate Memory

    Note over User, LLM: TURN EXECUTION & ACTIVE GROUNDING
    Engine->>Engine: Add memories to the user message
    Engine->>LLM: Stream prompt / request action
    LLM-->>Engine: Content Stream / Tool Call Delta
    
    alt Tool Execution Failure (Self-Correction)
        Note over Engine: Intercept error before next step
        Engine->>LLM: Reflection Prompt (recent steps and errors)
        LLM-->>Engine: Short advice
        Engine->>Engine: Add advice to the conversation
        Engine->>User: Show advice
    end

    Engine->>Memory: insert(request and answer), if the turn succeeded

    Note over User, LLM: SESSION EXIT / EPISODIC CONSOLIDATION
    User->>Engine: Exit Command (/exit or /clear)
    Engine->>LLM: Call post-mortem prompt with entire session transcript
    LLM-->>Engine: Structured Markdown Session Reflection Summary
    Engine->>User: Save summary to <state_dir>/memory/sessions/
    
    %% Long-term persistence
    Engine->>Memory: insert(summary_text, workspace_path)
    activate Memory
    Memory->>SQLite: Insert metadata & index in FTS5 table
    SQLite-->>Memory: row_id
    Memory-->>Engine: Ok(())
    Note over Memory,TVec: The next search embeds the text and adds it to the turbovec index
    deactivate Memory
    deactivate Engine
```

---

## 5. In-Memory Embedding Cache & Deduplication

The same text can be embedded several times in a session, and each ONNX evaluation takes up to ~1.5s.

`HelixMemoryEngine` incorporates an internal memory embedding cache:
*   **Bounded Cache**: Maintains an in-memory `HashMap<String, Vec<f32>>` bounded to 512 entries.
*   **Repeated Texts**: The same text is embedded only once while it is in the cache.

---

## 6. Memory Footprint

Measured with the release build on Linux x86_64 (8 cores), as resident memory (RSS) of an interactive session:

| Situation | Before 0.7.0 | 0.7.0 |
|---|---|---|
| At the prompt | 251 MB | **59 MB** |
| After the first turn in a new project | 257 MB | **61 MB** |
| While the embedding model is loaded | 257 MB | 224 MB |
| Two minutes after its last use | 257 MB | **89 MB** |
| Loaded again after that | 257 MB | 228 MB |
| With `HELIX_NO_MEMORY=1` | 58 MB | 59 MB |
| Time until the prompt appears | 1.4 s | 0.4 s |
| Size of the program | 78 MB | 61 MB |

The peak while the model loads is about 255 to 265 MB. Use `--no-memory` in containers with a 256 MB limit.

*   **Model**: The embedding model and ONNX Runtime take about 165 MB. They are loaded on a background thread when a project with saved memories is opened or searched, and dropped after two idle minutes. New memories are saved without the model and get their vector at the next search. If the model is missing or still loading, search uses keywords only.
*   **On disk**: One copy of the model (128 MB) in `<data_dir>/models` serves all projects. Set `FASTEMBED_CACHE_DIR` or `HF_HOME` to keep it elsewhere. Earlier versions stored a copy in `.fastembed_cache` in every project; these can be deleted.
*   **Index**: A 384-dimensional vector takes about 200 bytes with 4-bit quantization, so 100,000 memories need roughly 20 MB.
*   **Allocator**: glibc is told to return large blocks at once. Without that, loading the model again raised the total to 359 MB.

To measure a running session:

```bash
grep -E "VmRSS|VmHWM|Threads" /proc/$(pgrep -x helix)/status
```

---

## 7. Lexical & Semantic Hybrid Search (BM25 + Vector)

To match exact technical vocabulary (such as function names, API keys, error codes, and config tags) that dense vector embeddings might dilute, Helix implements a hybrid retrieval model:

1.  **Lexical Query (BM25)**: An FTS5-backed virtual table index in SQLite performs full-text search. Term occurrences are scored using the Okapi BM25 algorithm.
2.  **Semantic Query (Cosine)**: Dense 384-dimensional vectors are evaluated in the `turbovec` index using SIMD-optimized cosine similarity.
3.  **Reciprocal Rank Fusion (RRF)**: Merges the ranked outputs of both search stages, ensuring items matching either exact keyword tokens or broad conceptual intent rise to the top.

---

## 8. Post-Mortem Reflective Memory

Upon termination of a REPL session (via `/exit` or normal interrupt), Helix summarizes and stores the session:

```mermaid
graph LR
    History[Session History Buffer] --> Summarize[LLM Summarization Module]
    Summarize --> SummaryMarkdown[Markdown Session Summary]
    SummaryMarkdown --> File[File in state_dir/memory/sessions]
    SummaryMarkdown --> StoreSQL[SQLite: Text and Keywords]
    StoreSQL -->|at the next search| Vectorize[Vector from BGE-small, added to the index]
```

- **Summarization**: The engine passes the active session history to the LLM cloud/local engine, asking it to write a structured summary highlighting the goals achieved, technical decisions made, and outstanding issues.
- **Indexing**: The generated summary is written to `<state_dir>/memory/sessions/` and indexed in SQLite; it gets its vector at the next search. Summaries are redacted for secrets and only visible in the workspace they came from. Later sessions in the same workspace can find them.

### 8.1 What to Expect

A summary is much shorter than the session it describes, so many sessions can be searched without filling the context window. The cost is detail: a summary can omit things or get them wrong, and search can miss a relevant note. Check important facts against the code, and remove wrong notes with `/forget` or `/memory --clear`. Rules that must always apply belong in `AGENTS.md`, not in memory.
