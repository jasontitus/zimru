# Compared with zim-tools 3.8.0

`zimcheck`, `zimdump` and `zimsplit` follow the behavior of zim-tools 3.8.0
(libzim 9.8.2). The rules were found by running the official binaries on
hand-built archives and on Wikipedia archives of up to 4.6 GB; no upstream source
was used. `bench/parity.sh ARCHIVE UPSTREAM_DIR` repeats the comparison on an
archive of your own.

This page lists the known, intended differences. Please report others.

## zimcheck

Links are read by the rules of HTML, so some findings differ:

| In the page | zimru | 3.8.0 |
| --- | --- | --- |
| `caf&#233;`, `Bob&#39;s`, `caf&eacute;` | decoded | only `&amp;`, `&lt;`, `&gt;`, `&quot;` and `&apos;` are decoded; the rest is reported as dangling |
| `href=" foo "` | leads to `foo` | looks for an entry named ` foo ` |
| `HREF="x"`, `href=x`, a line break before `href`, `>` inside another attribute | read | skipped |
| `class="x"href="y"`, links in CDATA | read | skipped |
| `href="` without a closing quote; links in `<style>`, end tags and `<?…?>` | ignored | read |
| `..//..` from `a/b` | the archive root | out of bounds |
| pages typed `text/html;charset=…` or `text/html;raw=true` | checked | skipped |

Upstream also misses some dangling links, for a reason not visible from outside.
In every case the target is in no namespace of the archive:

| Archive | zimru | 3.8.0 |
| --- | --- | --- |
| `wikipedia_zh_chemistry_mini_2026-09` (15 MB) | 310 | 190 |
| `wikipedia_en-simple_all_maxi_2026-09` (3.1 GB) | 43 | 12 |
| `wikipedia_be_all_maxi_2026-06` (4.6 GB) | 34 | 27 |

Findings show a link with its character references decoded: search a page for
`caf&eacute;` when the report says `café`.

Other differences:

- `-R` lists the duplicates of small articles first. Upstream's order has no
  visible rule; the pairs are the same.
- `-I` decodes every cluster in full. Upstream passes an archive with a damaged
  cluster if its checksum was computed after the damage.
- `-I` also fails on redirect loops. Upstream leaves those to `-L`; `-A` reports
  them either way.
- The message for a damaged archive says what is damaged. After a failed `-I`
  the other checks still run; upstream stops there.
- Unreadable content is a finding with exit code 1. Upstream may abort.
- Metadata that cannot be read, such as a redirect to itself, is a finding.
  Upstream exits with 2.
- `-P` fails on a main page that redirects to itself.
- A redirect to an entry that does not exist is a finding of `-L`.
- `-D` is still accepted, without effect. Usage errors exit with 2, not 1.

## zimdump

- `--ns` selects a real namespace on every archive: `--ns=M` lists metadata, and
  `info` and `dump` honor it too. On modern archives upstream takes `--ns=M` to
  mean content whose path starts with `M/`. `--ns=A` means content there.
- `--url=M/Title` and `--url=W/mainPage` reach metadata and the main page entry,
  unless content has exactly that path. Upstream takes the prefix off and looks
  for an article `Title`.
- `dump` goes on after a redirect that is broken: one in a circle is written as
  it is, one to a missing entry is reported in `dump_errors.log`, with exit
  code 2. Upstream stops. A redirect to something that is not exported, such as
  metadata, is always a stub unless `--redirect` is given.
- Redirects to a file that `dump` had to move to `_exceptions/` lead there.
  Upstream links to the original path, where there is no file.
- When both `20` and `20/20` exist, `20` keeps its place and `20/20` goes to
  `_exceptions/`. Upstream may move either, and redirects to it then lead nowhere
  or to the wrong depth.
- Entries that need the same file name, such as `0` and `/0`, are all exported:
  the one with exactly that name keeps it, the others go to `_exceptions/`.
- File names of more than 255 bytes are cut as upstream does, but end in `~` and a
  digest instead of `~1`, `~2`, … Redirects lead to the shortened name; upstream's
  lead nowhere. A directory name that long makes upstream stop.
- Usage errors and unreadable files exit with 2. As upstream, a missing entry and
  `show` on a redirect exit with 255.
- `analyze` is an extension.

## zimwriterfs

- A page with `<meta http-equiv="refresh">` stays a page. Upstream turns it into
  a redirect entry, and gives up on the whole directory when the target is
  missing. Use `--redirects` for redirect entries.
- MIME types come from the extension and the first bytes, not from libmagic, so
  some differ (`text/csv` against `text/plain`, for example).
- Files whose names start with a dot are left out.
- `<title>` text that spans lines becomes one line.

## zimrecreate

A title with a line break is stored on one line, for the same reason.

## zimsplit

Existing output files are never overwritten.
