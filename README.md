# Zircon kernel (unofficial mirror)

This is the Zircon kernel and its documentation, taken from Google's
[Fuchsia repository](https://fuchsia.googlesource.com/fuchsia/+/HEAD/zircon/)
and updated every day. It is not an official Google project. Please report bugs
and send changes to [Fuchsia](https://fuchsia.dev/fuchsia-src/contribute).

| Folder | What is in it |
|---|---|
| [`zircon/kernel`](zircon/kernel) | The kernel: scheduler, memory, message passing, CPU support |
| [`zircon/system`](zircon/system) | Core libraries and system code that sit on top of the kernel |
| [`docs/concepts/kernel`](docs/concepts/kernel) | How the kernel works; start here |
| [`docs/reference/kernel_objects`](docs/reference/kernel_objects) | The objects programs use: processes, threads, channels, memory |

- **It does not build on its own.** The build needs the full Fuchsia tree: see
  [fuchsia-fuchsia](https://github.com/Carthigan-Open-Source/fuchsia-fuchsia)
  or the [official instructions](https://fuchsia.dev/fuchsia-src/get-started).
- **Commit IDs differ from Google's.** The history holds only the commits that
  touched these folders, so each one had to be rewritten. Authors, dates and
  messages are unchanged.
- **Licences:** see [`zircon/LICENSE`](zircon/LICENSE) and [`LICENSE`](LICENSE).
