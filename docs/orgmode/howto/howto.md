## How-to — corpus I/O by language

Same job in every language: open a corpus, ingest a `.con`, select, read a hash.

### Rust

``` rust
use readcon_db::{ConCorpus, Select};

let db = ConCorpus::open("/tmp/corpus")?;
db.append_trajectory_path(1, "run.con")?;
let keys = db.select(
    &Select::new()
        .trajectory(1)
        .require_symbol("Cu")
        .natoms_range(1, 10_000)
        .limit(100),
)?;
let h = db.frame_hash(keys[0])?;
let frame = db.get_frame(keys[0])?;
```

Exact match: `Select::new().exact_hash(h.to_bytes())`.

### Python

``` python
from readcon_db import ConCorpus

db = ConCorpus("/tmp/corpus")
db.append_trajectory(1, "run.con")
keys = db.select(symbol="Cu")
traj_id, frame_idx = keys[0]
h = db.frame_hash(traj_id, frame_idx)
text = db.get_frame_text(traj_id, frame_idx)
```

`maturin develop --features python` from a checkout. Module name is `readcon_db`. Streaming append, `StoredFrame`, and compressed files: . The 0.2.1 changes: .

### C / C++

``` c
#include "readcon-db.h"

size_t id;
uint32_t n_frames;
rkrdb_open("/tmp/corpus", &id);
rkrdb_append_trajectory(id, 1, "run.con", &n_frames);
/* traj_id -1 matches every trajectory; limit 0 means no limit */
rkrdb_select_basic(id, -1, "Cu", 0, UINT32_MAX, 0);
for (int i = 0; i < rkrdb_result_count(id); i++) {
    uint64_t traj;
    uint32_t frame;
    rkrdb_result_key(id, i, &traj, &frame);
}
rkrdb_close(id);
```

Each call returns `RKRDB_OK` on success, and `rkrdb_last_error` copies the message of the last failure into a caller buffer. C++ RAII: `readcon_db::Corpus`. MPI pack/bcast takes the **caller** communicator (`readcon-db-mpi.h`). The library does not call `MPI_Init`. Details: .

### Fortran

`fortran/ReadConDb` is `bind(C)` over the same `rkrdb_*` ABI. Build with `pkg-config --cflags --libs readcon-db` after a prefix install, or the clib tarball. Details: .

### Many writers

Do not open one LMDB env from two writers. Partition with (`shard-init`, `shard-ingest`, `drain`, `join-drained`).

### Units and H5MD

Stamp incoming units on append; `collect_h5md` / `export_h5md` emit one `[T][N][3]` trajectory. CON text stays authoritative. .
