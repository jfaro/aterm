# Server memory bench

`run.py` measures how much memory the aterm server holds with 10 busy panes. It
starts its own server on a private socket under `/tmp`, so it never touches the
server you are using.

Each run opens 10 panes at 77x205 that replay `gen.py` output: 4 panes with
10,000 scrollback lines and 6 smaller ones, 48,800 lines in total. It then
marks 3 panes seen, archives them, and closes 3 more. It prints the server's
RSS after each step and the CPU time the server spent taking in the output.

## Run it

```sh
cargo build --release
python3 bench/memory/run.py target/release/aterm
```

- `--runs N` sets the number of runs (default 3). The summary gives the median and range.
- `--max-loaded-mib MIB` exits 1 when the median loaded RSS is above `MIB`.
- `--footprint-dir DIR` saves `footprint <pid>` output on macOS after loading and
  after closing panes. It shows malloc zones such as `MALLOC_SMALL`, which RSS
  does not split out.

A run fails, and the script exits 1, if any pane does not reach its expected
scrollback length. That check proves the output reached the server.

RSS comes from `/proc/<pid>/status` on Linux and from `ps -o rss=` on macOS.

## Compare two builds

Build each commit and run the script against each binary on the same machine.
Close other heavy programs first, because RSS also depends on memory pressure.
