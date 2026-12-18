# Entropy quality tests

This document describes how we test the quality of the entropy sources used to
seed the Zircon CPRNG.

## Theoretical concerns

Approximately speaking, it's sometimes easy to tell that a stream of numbers is
not random by recognizing a pattern in it. It's impossible to be sure that the
numbers are truly random. The state of the art seems to be running several
statistical tests on the data, and hoping to detect any exploitable weaknesses.

The problem of testing for randomness gets more difficult when the random
numbers aren't perfectly random (when their distributions aren't uniform, or
when there are some limited correlations between numbers in the sequence). A
stream of non-perfect random numbers still contains some randomness, but it's
hard to determine how random it is.

For our purposes, a good measure of how much randomness is contained in a stream
of non-perfectly random numbers is the min-entropy. This is related to the
Shannon entropy used in information theory, but is always takes a smaller value.
The min-entropy controls how much randomness we can reliably extract from the
entropy source; see, for example,
[Randomness extractor#Formal definition of extractors][randomness-extractor]{:.external}.

From a practical standpoint, we can use the test suite described in US NIST
SP800-90B to analyze samples of random from an entropy source. A prototype
implementation for the tests is available from
[NIST SP800-90B Entropy Assessment][nist-entropy-assessment]{:.external}. The
suite takes a sample data file (say, 1MB of random bytes) as input. The nice
thing about this test suite is that it can handle non-perfect RNGs, and it
reports an estimate for how much min-entropy is contained in each byte of the
random data stream.

### The importance of testing unprocessed data

After drawing entropy from our entropy sources, we will mix it into the CPRNG in
a "safe" way that basically gets rid of detectable correlations and
distributional imperfections in the raw random byte stream from the entropy
source. This is a very important thing to do when actually generating random
numbers to use, but we must avoid this mixing and processing phase when testing
the entropy source itself.

For a stark example of why it's important to test unprocessed data if we want to
test our actual entropy sources, here's an experiment. It should run on any
modern linux system with OpenSSL installed.

```none {:.devsite-disable-click-to-copy}
    head -c 1000000 /dev/zero >zero.bin
    openssl enc -aes-256-ctr -in zero.bin -out random.bin -nosalt -k "password"
```

This takes one million bytes from /dev/zero, encrypts them via AES-256, with a
weak password and no salt (a terrible crypto scheme, of course!). The fact that
the output looks like good random data is a sign that AES is working as
intended, but this demonstrates the risk of estimating entropy content from
processed data: together, /dev/zero and "password" provide ~0 bits of entropy,
but our tests are way more optimistic about the resulting data!

For a more concrete Zircon-related example, consider jitterentropy (the RNG
discussed in [CPU-Jitter-NPTRNG][jitterentropy-doc]{:.external}).
Jitterentropy draws entropy from variations in CPU timing. The unprocessed data
are how long it took to run a certain block of CPU- and memory-intensive code
(in nanoseconds). Naturally, these time data are not perfectly random: there's
an average value that they center around, with some fluctuations. Each
individual data sample might be several bits (e.g. a 64-bit integer) but only
contribute 1 bit or less of min-entropy.

The full jitterentropy RNG code takes several raw time data samples and
processes them into a single random output (by shifting through a LFSR, among
other things). If we test the processed output, we're seeing apparent randomness
both from the actual timing variations and from the LFSR. We want to focus on
just the timing variation, so we should test the raw time samples. Note that
jitterentropy's built-in processing can be turned on and off via the
`kernel.jitterentropy.raw` cmdline.

## Quality test implementation

As mentioned above, the NIST test suite takes a file full of random bytes as
input. We collect those bytes on a Zircon system (possibly with a thin Fuchsia
layer on top), then usually export them to a more capable workstation to run the
test suite.

## Boot-time tests

Some of our entropy sources are read during boot, before userspace is started.
To test these entropy sources in a realistic environment, we run the tests
during boot. The relevant code is in
`//zircon/kernel/lib/crypto/entropy/quality_test.rs`, and the basic idea is that
the kernel allocates a large static buffer to hold test data during early boot
(before the VMM is up, so before it's possible to allocate a VMO). Later on, the
data is copied into a VMO, and userboot forwards it to component manager, which
presents it as a pseudo-file at `/boot/kernel/debug/entropy.bin`. Userspace tools
can read this file and export the data for offline analysis.

### Boot-time tests: building

Since the boot-time entropy test requires that a large block of memory be
permanently reserved (for the temporary, pre-VMM buffer), we don't usually build
the entropy test mode into the kernel. The tests are enabled by passing
`ENABLE_ENTROPY_COLLECTOR_TEST=1` in `kernel_extra_defines` via `fx set`:

```posix-terminal
fx set <product>.<board> --args='kernel_extra_defines=["ENABLE_ENTROPY_COLLECTOR_TEST=1"]'
```

You can also pass `ENTROPY_COLLECTOR_TEST_MAXLEN=<bytes>` in
`kernel_extra_defines` to override the statically allocated sample buffer size
(default 1 MiB), or `JITTERENTROPY_MEM_SIZE=<bytes>` to override
jitterentropy's working memory buffer size (default 64 KiB).

### Boot-time tests: configuring

The boot-time tests are controlled via kernel cmdlines. The relevant cmdlines
are `kernel.entropy-test.*`, documented in
[kernel command line][kernel-cmdline].

Some entropy sources, notably jitterentropy, have parameter values that can be
tweaked via kernel cmdline. Again, see [kernel command line][kernel-cmdline]
for further details.

### Boot-time tests: running

The boot-time tests will run automatically during boot, as long as the correct
kernel cmdlines are passed (if there are problems with the cmdlines, error
messages will be printed instead). The tests run just before the first stage of
RNG seeding, which happens at LK\_INIT\_LEVEL\_PLATFORM\_EARLY, shortly before
the heap and VMM are brought up. If running a large test, boot will often slow
down noticeably. For example, collecting 128kB of data from jitterentropy on
rpi3 can take around a minute, depending on the parameter values.

## Run-time tests

Note: User-mode run-time testing is currently unimplemented.

Current rough ideas: only the kernel can trigger hwrng reads. To test,
userspace issues a kernel command (e.g. `k hwrng test`), with some arguments to
specify the test source and length. The kernel collects random bytes into the
existing VMO-backed pseudo-file at `/boot/kernel/debug/entropy.bin`, assuming
that this is safely writeable. Currently unimplemented; blocked by lack of a
userspace HWRNG driver. Can test the VMO-rewriting mechanism first.

## Test data export

Test data is saved in `/boot/kernel/debug/entropy.bin` in the Zircon system
under test. Copy it to your host machine with `ffx component copy` (works over
both USB and network targets) or `fx cp`:

```posix-terminal
ffx component copy /bootstrap/console-launcher::in::/boot/kernel/debug/entropy.bin ./entropy.bin
```

## Running the NIST test suite {:#running-the-nist-test-suite}

Note: The NIST tests aren't mirrored in Fuchsia. Clone and build them from the
[NIST SP800-90B Entropy Assessment][nist-entropy-assessment]{:.external}
repository.

The C++ NIST SP800-90B suite (under `cpp/`) provides three main tools:
`ea_iid`, `ea_non_iid`, and `ea_restart`. The `ea_iid` tool validates
independent, identically distributed (IID) entropy sources, while `ea_non_iid`
estimates min-entropy for non-IID sources (such as jitterentropy, where
consecutive timing samples are not independent):

```posix-terminal
make -C /path/to/SP800-90B_EntropyAssessment/cpp non_iid
/path/to/SP800-90B_EntropyAssessment/cpp/ea_non_iid ./entropy.bin 8
```

`ea_non_iid` reports both `H_original` (byte-level estimate) and `H_bitstring`
(bit-level estimate), and uses `min(H_original, 8 * H_bitstring)` as the
conservative min-entropy estimate in bits per byte. See the NIST SP800-90B
repository documentation for additional options and restart testing
(`ea_restart`).

## Future directions

### Automation

It would be nice to automate the process of building, configuring, and running a
quality test. As a first step, it should be easy to write a shell script to
perform these steps. Even better would be to use the testing infrastructure to
run entropy collector quality tests this automatically, mostly to reduce bit-rot
in the test code. Failing automation, we have to rely on humans to periodically
run the tests (or to fix the tests when they break).

<!-- Reference links -->

[jitterentropy-doc]: http://www.chronox.de/jent/doc/CPU-Jitter-NPTRNG.html
[kernel-cmdline]: /docs/reference/kernel/kernel_cmdline.md
[nist-entropy-assessment]: https://github.com/usnistgov/SP800-90B_EntropyAssessment
[randomness-extractor]: https://en.wikipedia.org/wiki/Randomness_extractor#Formal_definition_of_extractors
