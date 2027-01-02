#!/usr/bin/env python3
"""Check Task reporting evidence in a pull request description (ADR-0142).

Every change to this repository is made through af Tasks, and its pull request description
carries the `af task report` of those Tasks. This check reads only the pull request event
payload GitHub hands the workflow (`$GITHUB_EVENT_PATH`): no API call, no token. It cannot
compare the report with the Store it came from, which lives on the author's machine; it
checks that a well-formed block is there.

A pull request opened by Dependabot, or from a `release/` branch of this repository itself (a
fork's branch of that name is not), is exempt. A trusted, verified AFL run report makes the
legacy block optional. Otherwise exactly one legacy block is required. Any legacy block must
have the begin marker, then the end marker, and between them at
least one pipeline line (`**name@version**: ` and its steps, or `**unknown pipeline**: not
retained` for a Task whose plan is not retained), then the round table: a header with exactly
the six v1 columns in order, a separator row of that width, at least one round row, and a last
row whose Task cell starts with `Total:`. Every non-blank line after the separator, up to the
first blank line, is a row, with or without its outer `|` (GitHub renders both as rows), and
has exactly six cells; a round row's Round, Task and Outcome cells have visible content once
HTML comments are removed. A marker inside a fenced (``` or ~~~) or an indented code block is
text, not a marker: a block shown as code does not count, including one indented right after a
heading, a thematic break, a fence, an HTML block or a list item, which end a paragraph. Nor
is a marker inside a raw HTML block, opened by `<pre>`, `<script>`, `<style>` or `<textarea>` and
running to the first line that holds a closing tag of any of the four: GitHub shows its lines as
literal text, or not at all. Between the markers, a pipeline line or a table line counts only
for what GitHub renders of it as Markdown: not in a code block, not inside an HTML block, which
a fence inside it does not end, and not inside an HTML comment, which the browser keeps open
from its `<!--`, in an HTML block or inline in a paragraph, across blank lines and blocks, to
the first `-->` of raw HTML after it, nor inside the quoted attribute value of a tag an HTML
block leaves open, up to that quote in raw HTML, nor starting inside a code span opened on a
paragraph line above it, which GitHub shows as code.

The description also carries additions and deletions per area (ADR-0195): exactly one block
between `<!-- af-pr-lines:v1 -->` and `<!-- /af-pr-lines -->`, rendered as text by the same
rules, with the title `**Lines added: <figure>**` and one Area/Changes/+/−/Share of additions table.
Bold parents and NBSP-indented crate/code-kind children share this table. Separate +/− bars
share the largest sibling addition or deletion count as their scale; children have their own
sibling scale. Bars use up to twelve cells with half-up eighths, positive slivers and blank zeros.
Deletion-only
changes retain it with title 0; only an empty numeric diff uses `**Lines added: none**` alone.
Given the pull request's commits — the event's `base.sha` and `head.sha`, which the workflow
fetched, or `--diff BASE HEAD` — the whole block is rendered again and one that differs is
refused, with the block to paste; without them the shape alone is checked, and the check says so.

A pull request whose commits add quarantined tests (ADR-0268, amended 2026-10-30) carries one
more block, between `<!-- af-pr-quarantine:v1 -->` and `<!-- /af-pr-quarantine -->`: the title
`**Quarantined tests added: N**` and the table of tests, states, expiry dates and reasons that
`scripts/pr-quarantine.py` prints. Its markers count by the same rules, and not inside an HTML
comment either. Given the commits, the block is rendered again from `.config/test-quarantine.json`
at their fork point and at the head: when they add a quarantined test, a missing block or one
that differs is refused, with the block to paste; when they add none, a block is refused as
stale and no block passes. Without the commits only a block present is checked, for its shape,
and the check says so.

With `--refresh-into FILE` (ADR-0270) a lines block that differs from the rendered one, or is
absent, is not refused: when the Task reporting evidence passes, the description is written to
FILE with the text between the lines markers replaced by the rendered block (the markers and every
other byte kept), or, without the markers, with the block inserted after a blank line right after
the report's end marker (at the end of a description without one), and the check passes. A block
that matches writes nothing. Missing What or Why prose, a bad Task report block or quarantine
block, more than one lines block, or a marker without its pair still fails as without the flag,
and writes nothing. The workflow writes FILE back as the description; this script calls no API
itself.

Non-exempt descriptions also need visible prose under both `## What` and `## Why`.
An empty section or one containing only the template's HTML guidance does not pass.

The workflow runs this script as the base branch holds it, on `pull_request_target`, so a pull
request can change neither the check nor the workflow that runs it (ADR-0142).

    check-pr-report.py [--event PATH]      the event payload (default: $GITHUB_EVENT_PATH)
    check-pr-report.py --body FILE         a description on its own, as a local check
    ... [--repo DIR] [--diff BASE HEAD]    the commits the lines and quarantine blocks are
                                           rendered from
    ... --no-diff                          check the blocks' shape only
    ... --refresh-into FILE                write the description with a stale block refreshed
"""
import argparse
from collections import Counter
from html import unescape
from html.parser import HTMLParser
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

BEGIN = '<!-- af-task-report:v1 -->'
END = '<!-- /af-task-report -->'
WAIVER_BEGIN = '<!-- af-gap-waiver:v1 -->'
AFL_REPORT_V1_BEGIN = '<!-- afl-run-report@1 '
AFL_REPORT_V2_BEGIN = '<!-- afl-run-report@2 '
# The v1 round table header, exactly and in this order (ADR-0142).
COLUMNS = ['Round', 'Task', 'Outcome', 'Findings', 'Tokens', 'Active']
# The cells every round row fills: the row numbers its round, names its Task and says how it
# ended.
REQUIRED = ['Round', 'Task', 'Outcome']
# The Task cell of the table's last row, the totals row, starts with this text.
TOTAL = 'Total:'
# A pipeline line: `**name@version**: ` and at least one visible character of its steps.
PIPELINE = re.compile(r'^\*\*[^*\s]+@[^*\s]+\*\*: +\S')
# The pipeline line `af task report` prints for a Task whose plan is no longer retained (it was
# collected) or that never reached planning.
UNKNOWN_PIPELINE = '**unknown pipeline**: not retained'
# An HTML comment, or one left open to the end of the cell: neither is visible.
COMMENT = re.compile(r'<!--.*?(?:-->|$)', re.DOTALL)
FENCE = re.compile(r'^ {0,3}(`{3,}|~{3,})(.*)$')
# The blocks that end a paragraph (CommonMark 0.31): an ATX heading, a setext heading's
# underline, a thematic break and a list item; fences and HTML blocks are matched apart.
ATX = re.compile(r'^ {0,3}(#{1,6})(?:[ \t]+(.*)|$)')
SETEXT = re.compile(r'^ {0,3}(?:=+|-+)[ \t]*$')
THEMATIC = re.compile(r'^ {0,3}(?:(?:\*[ \t]*){3,}|(?:-[ \t]*){3,}|(?:_[ \t]*){3,})$')
LIST_ITEM = re.compile(r'^ {0,3}([-+*]|(\d{1,9})[.)])(?:[ \t]+(\S?)|$)')
# HTML block starts (CommonMark 4.6), matched on a line indented at most three columns: raw
# text (type 1), a comment (2), a processing instruction (3), a declaration (4), CDATA (5), a
# block-level tag (6) and any other lone tag (7). Types 6 and 7 end at a blank line.
HTML_RAW = re.compile(r'<(script|pre|style|textarea)(?:[ \t>]|$)', re.IGNORECASE)
# The type 6 names are those GitHub's renderer holds (GFM 0.29), checked against what GitHub
# renders: `source` is one, and `search`, which only the newer CommonMark 0.31 list adds, is
# not, so a lone `<search>` is a type 7 block, which cannot interrupt a paragraph.
HTML_BLOCK = re.compile(
    r'</?(?:address|article|aside|base|basefont|blockquote|body|caption|center|col|colgroup|dd'
    r'|details|dialog|dir|div|dl|dt|fieldset|figcaption|figure|footer|form|frame|frameset'
    r'|h[1-6]|head|header|hr|html|iframe|legend|li|link|main|menu|menuitem|nav|noframes|ol'
    r'|optgroup|option|p|param|section|source|summary|table|tbody|td|tfoot|th|thead|title|tr'
    r'|track|ul)(?:[ \t]|/?>|$)', re.IGNORECASE)
HTML_TAG = re.compile(
    r'(?:<[A-Za-z][A-Za-z0-9-]*(?:[ \t]+[A-Za-z_:][\w.:-]*(?:[ \t]*=[ \t]*(?:[^ \t"\'=<>`]+'
    r'|\'[^\']*\'|"[^"]*"))?)*[ \t]*/?>|</[A-Za-z][A-Za-z0-9-]*[ \t]*>)[ \t]*$')
# A closing tag of a type 1 name, which is not a type 7 block either.
RAW_CLOSE = re.compile(r'</(?:script|pre|style|textarea)(?![A-Za-z0-9-])', re.IGNORECASE)
# The end condition of an HTML block: the texts any of which ends it on the line holding one.
# A raw block (type 1) ends at the closing tag of any of the four names, not only its own, as
# GitHub renders it; a comment (type 2) at `-->`; a block that ends at a blank line at none.
RAW_ENDS = ('</script>', '</pre>', '</style>', '</textarea>')
COMMENT_ENDS = ('-->',)
BLANK = ()
# Raw HTML inside a paragraph, a heading or a table cell (CommonMark 6.6): a comment, a
# processing instruction, a declaration, CDATA, an open tag or a closing tag; it may span the
# lines of a paragraph. An autolink is not raw HTML, and is matched first.
INLINE_HTML = re.compile(
    r'<!---?>|<!--.*?-->|<\?.*?\?>|<![A-Za-z][^>]*>|<!\[CDATA\[.*?\]\]>'
    r'|<[A-Za-z][A-Za-z0-9-]*(?:\s+[A-Za-z_:][\w.:-]*(?:\s*=\s*(?:[^\s"\'=<>`]+|\'[^\']*\''
    r'|"[^"]*"))?)*\s*/?>|</[A-Za-z][A-Za-z0-9-]*\s*>', re.DOTALL)
AUTOLINK = re.compile(r'<[A-Za-z][A-Za-z0-9+.-]{1,31}:[^\s<>]*>|<[^\s<>@\\]+@[A-Za-z0-9.-]+>')
PUNCTUATION = set('!"#$%&\'()*+,-./:;<=>?@[\\]^_`{|}~')
LINES_BEGIN = '<!-- af-pr-lines:v1 -->'
LINES_END = '<!-- /af-pr-lines -->'
QUARANTINE_BEGIN = '<!-- af-pr-quarantine:v1 -->'
QUARANTINE_END = '<!-- /af-pr-quarantine -->'
EXEMPT_AUTHORS = {'dependabot[bot]'}
EXEMPT_BRANCH_PREFIX = 'release/'
HOW = ('Run `af task report TASK_ID...` for the af Tasks that made this change (from the '
       'repository, with the same --state if you used one) and paste its whole output, both '
       'markers included, into the "af task report" section of the description.')


def split(line):
    """The cells of `line` as GitHub splits a table row, whether or not it has its outer `|`,
    and whether a trailing `|` closed the last one.

    A backslash escapes the character after it, so `\\|` stays inside its cell, and every
    other `|` ends one; a leading `|` opens the first cell and a trailing `|` closes the last.
    """
    line = line.strip()
    found, cell, n, closed = [], '', 0, False
    while n < len(line):
        char = line[n]
        closed = char == '|'
        if char == '\\' and n + 1 < len(line):
            cell += line[n:n + 2]
            n += 2
            continue
        if char == '|':
            found.append(cell.strip())
            cell = ''
        else:
            cell += char
        n += 1
    if not closed:
        found.append(cell.strip())
    if line.startswith('|') and found:
        found.pop(0)
    return found, closed


def cells(line):
    """The cells of one Markdown table row written with both outer `|`, or None for any other
    line."""
    line = line.strip()
    if not line.startswith('|') or len(line) < 2:
        return None
    row, closed = split(line)
    return row if closed else None


def visible(cell):
    """What a cell shows once its HTML comments are removed."""
    return COMMENT.sub('', cell).strip()


def plural(n, one, many):
    return f'{n} {one if n == 1 else many}'


def is_separator(row):
    return bool(row) and all(cell and set(cell) <= set(':-') and '-' in cell for cell in row)


def html_block(text, paragraph):
    """The HTML block the stripped line `text` opens, as (opener length, end condition), or
    None. The end condition is the text whose line ends the block, searched after the opener,
    or BLANK for a block that ends at a blank line. A type 7 block, any other lone tag, cannot
    interrupt a paragraph (CommonMark 4.6)."""
    for opener, end in (('<!--', COMMENT_ENDS), ('<?', ('?>',)), ('<![CDATA[', (']]>',))):
        if text.startswith(opener):
            return len(opener), end
    if HTML_RAW.match(text):
        return 1, RAW_ENDS
    if re.match(r'<![A-Za-z]', text):
        return 2, ('>',)
    if HTML_BLOCK.match(text) or (not paragraph and HTML_TAG.match(text)
                                  and not RAW_CLOSE.match(text)):
        return 1, BLANK
    return None


def ends_paragraph(line, paragraph):
    """Whether `line`, indented at most three columns, is a block after which no paragraph is
    open: an ATX heading, a setext heading's underline (only under a paragraph), a thematic
    break, or a list item. A list item interrupts a paragraph only when it has text and, if
    ordered, starts at 1; otherwise its line continues the paragraph."""
    if ATX.match(line) or THEMATIC.match(line) or (paragraph and SETEXT.match(line)):
        return True
    item = LIST_ITEM.match(line)
    if not item:
        return False
    return not paragraph or bool(item.group(3)) and (item.group(2) is None
                                                     or int(item.group(2)) == 1)


def closes(end, text):
    """Whether `text` holds the end condition `end` of an HTML block."""
    return any(token in text.lower() for token in end)


class Comments:
    """Where the browser hides text in an HTML comment, fed the raw HTML GitHub emits in order.

    The comment state is the browser's, not Markdown's: a `<!--` opened in an HTML block, or
    inline in a paragraph, stays open across the end of that block, blank lines and the blocks
    after it, until the first `-->` of raw HTML (an HTML block or inline raw HTML). Markdown
    text never closes it, as GitHub escapes its `>`. A `<!--` inside a tag's quoted attribute
    value opens nothing. `<?`, `<!` and `</` not starting a tag open a bogus comment, which ends
    at the first `>`. A tag an HTML block leaves inside a quoted attribute value at its blank
    line likewise hides what follows, up to that quote in raw HTML, which Markdown text never
    holds either, as GitHub escapes its `"`.
    """

    def __init__(self):
        self.close = None  # the text that ends the open comment, or None
        self.tag = None  # inside a tag: '' or '=', or the quote of an attribute value

    def hides(self):
        """Whether the browser hides the text it reads next: in a comment, or in a tag's
        quoted attribute value."""
        return bool(self.close) or self.tag in ('"', "'")

    def feed(self, text, start=0, end=None):
        """Read the raw HTML `text[start:end]`; return the (start, end) spans it hides."""
        end = len(text) if end is None else end
        hidden, n = [], start
        while n < end:
            if self.close:
                ends = (self.close, '--!>') if self.close == '-->' else (self.close,)
                found = min(((at, close) for close in ends
                             if (at := text.find(close, n, end)) != -1), default=None)
                if not found:
                    hidden.append((n, end))
                    return hidden
                at, close = found
                hidden.append((n, at + len(close)))
                n, self.close = at + len(close), None
            elif self.tag in ('"', "'"):
                at = text.find(self.tag, n, end)
                if at == -1:
                    return hidden
                n, self.tag = at + 1, ''
            elif self.tag is not None:
                char = text[n]
                if char == '>':
                    self.tag = None
                elif char in '"\'' and self.tag == '=':
                    self.tag = char
                elif not char.isspace():
                    self.tag = '=' if char == '=' else ''
                n += 1
            else:
                at = text.find('<', n, end)
                if at == -1:
                    return hidden
                rest = text[at:at + 6]
                if rest.startswith(('<!-->', '<!--->')):
                    width = 5 if rest.startswith('<!-->') else 6
                    hidden.append((at, at + width))
                    n = at + width
                elif rest.startswith('<!--'):
                    hidden.append((at, at + 4))
                    n, self.close = at + 4, '-->'
                elif re.match(r'</?[A-Za-z]', rest):
                    n, self.tag = at + 1, ''
                elif rest.startswith(('<!', '<?')) or (rest.startswith('</') and rest[2:3] != '>'
                                                       and at + 2 < end):
                    hidden.append((at, at + 2))
                    n, self.close = at + 2, '>'
                else:
                    n = at + 1
        return hidden


def inline(text):
    """The code spans and the raw HTML in the inline content `text` of a paragraph, a heading
    or a table cell, as (kind, start, end): kind `code` for a code span, its backtick strings
    included, which may span the lines of a paragraph; kind `html` for raw HTML Markdown passes
    through, not escaped by a backslash, not in a code span, and complete within `text`, or
    Markdown shows it as text."""
    n = 0
    while n < len(text):
        char = text[n]
        if char == '\\' and n + 1 < len(text) and text[n + 1] in PUNCTUATION:
            n += 2
        elif char == '`':
            ticks = len(text[n:]) - len(text[n:].lstrip('`'))
            closing = re.compile(r'(?<!`)' + '`' * ticks + r'(?!`)').search(text, n + ticks)
            if closing:
                yield 'code', n, closing.end()
            n = closing.end() if closing else n + ticks
        elif char == '<' and (link := AUTOLINK.match(text, n)):
            n = link.end()
        elif char == '<' and (raw := INLINE_HTML.match(text, n)):
            yield 'html', n, raw.end()
            n = raw.end()
        else:
            n += 1


def unrendered(lines, commented=None):
    """Which lines GitHub does not render as Markdown, and what it shows of the others, as
    (code, raw, spanned, shown). A set given as `commented` gets the indexes of the HTML block
    lines that start inside an HTML comment or a tag's quoted attribute value (see Comments).

    `code` holds the indexes of the lines rendered as code: inside a fenced code block, its
    fences included, or in an indented code block (four columns of indent, not continuing a
    paragraph). `raw` holds those of a raw HTML block (`<pre>`, `<script>`, `<style>` or
    `<textarea>`), its opening and closing lines included, which GitHub shows as literal text
    or hides. `spanned` holds those of the paragraph lines that start inside a code span opened
    on a line above them. `shown` holds each line as GitHub renders it as Markdown: a code line
    or a line of any HTML block as nothing, a spanned line after its span's opening backticks,
    and any other line without what an HTML comment or an open tag's quoted attribute value
    hides of it (see Comments), a line wholly hidden reading as a blank one.

    An ATX or setext heading, a thematic break, a fenced code block, an HTML block and a list
    item each end a paragraph, so a line indented four columns right after one, with no blank
    line between, is code. A line inside an HTML block, such as the multi-line comment of the
    pull request template's guidance, is not code however far it is indented; a fence opened
    inside an HTML block other than a comment or a raw block still counts as code, the stricter
    reading, but its lines stay the HTML block's up to the block's end, as GitHub shows them,
    and the fence runs on past that end to its own close. A raw block runs to the first line
    holding a closing tag of any of its four names,
    or to the end: a fence inside it is its text and opens nothing. A tag nested inside an HTML
    block does not change where that block ends (CommonMark 4.6), so a `<pre>` inside a `<div>`
    opens no raw block. List items are not modelled as containers: a line indented under one
    counts as code, again the stricter reading. The inline content of a paragraph spans its
    lines, while each row of a table is its own: a comment opened in one row and closed in the
    next is text, and so is a backtick string, which opens no code span across rows. A table
    takes its header from the paragraph line right above its delimiter row, so a code span
    opened above that line does not reach into the table.
    """
    code, raw, spanned, shown = set(), set(), set(), list(lines)
    comments, run = Comments(), []
    fence, html, paragraph, table = None, None, False, False
    # The tag state an HTML block opened in, which its end restores (see block_line).
    carried = None

    def flush():
        """Read the inline content of the lines in `run`, and show what it does not hide."""
        if not run:
            return
        text = '\n'.join(lines[n] for n in run)
        hidden, at, spans = [False] * len(text), 0, []
        for kind, start, end in inline(text):
            if kind == 'code':
                spans.append((start, end))
                continue
            # The text between raw HTML is escaped: it neither opens nor closes a comment.
            gone = ([(at, start)] if comments.hides() else []) + comments.feed(text, start, end)
            for first, last in gone:
                hidden[first:last] = [True] * (last - first)
            at = end
        if comments.hides():
            hidden[at:] = [True] * (len(text) - at)
        offset = 0
        for n in run:
            line = lines[n]
            gone = hidden[offset:offset + len(line)]
            shown[n] = ''.join(char for char, hide in zip(line, gone) if not hide)
            # A line that starts inside a code span opened on a line above it is that span's
            # code: it reads with the span's opening backticks before it, so neither a pipeline
            # line nor a table row.
            opened = next((start for start, end in spans if start < offset < end), None)
            if opened is not None and not hidden[offset]:
                ticks = len(text[opened:]) - len(text[opened:].lstrip('`'))
                shown[n] = '`' * ticks + shown[n]
                spanned.add(n)
            offset += len(line) + 1
        run.clear()

    def block_line(n, line, end):
        """Read line `n` of the open HTML block whose end condition is `end`; return `end`, or
        None when the line ends the block."""
        if end == BLANK and not line.strip():
            # A tag left in a quoted attribute value runs on into what GitHub renders next;
            # any other tag left open ends at the `>` of the next element.
            if comments.tag not in ('"', "'"):
                comments.tag = None
            return None
        if end == RAW_ENDS:
            raw.add(n)
        shown[n] = ''
        if commented is not None and comments.hides():
            commented.add(n)
        comments.feed(line)
        if closes(end, line):
            comments.tag = carried
            return None
        return end

    for n, line in enumerate(lines):
        if fence:
            code.add(n)
            shown[n] = ''
            if html is not None:
                html = block_line(n, line, html)
            closing = FENCE.match(line)
            if (closing and closing.group(1)[0] == fence[0]
                    and len(closing.group(1)) >= len(fence) and not closing.group(2).strip()):
                fence = None
            continue
        opening = FENCE.match(line)
        opening = opening if opening and not (
            opening.group(1)[0] == '`' and '`' in opening.group(2)) else None
        if html is not None:
            if opening and html not in (COMMENT_ENDS, RAW_ENDS):
                # The fence is the HTML block's text up to the block's end, yet counts as code.
                fence = opening.group(1)
                code.add(n)
            html = block_line(n, line, html)
            paragraph = False
            continue
        if opening:
            flush()
            fence, table = opening.group(1), False
            code.add(n)
            shown[n] = ''
            paragraph = False
            continue
        if not line.strip():
            flush()
            paragraph = table = False
            continue
        indent = len(line) - len(line.lstrip(' \t'))
        if len(line[:indent].expandtabs(4)) >= 4:
            if not paragraph:
                flush()
                table = False
                code.add(n)
                shown[n] = ''
            else:
                if table:
                    flush()
                run.append(n)
            continue
        text = line.strip()
        if block := html_block(text, paragraph):
            flush()
            opener, end = block
            if end == RAW_ENDS:
                raw.add(n)
            shown[n], table, carried = '', False, comments.tag
            if commented is not None and comments.hides():
                commented.add(n)
            comments.feed(line)
            if end == BLANK or not closes(end, text[opener:]):
                html = end
            else:
                comments.tag = carried
            paragraph = False
            continue
        breaks = ends_paragraph(line, True)
        row = split(line)[0]
        if table and not breaks:
            flush()
            run.append(n)
        elif (run and run[-1] == n - 1 and '|' in line and is_separator(row)
              and len(split(lines[n - 1])[0]) == len(row)):
            # A delimiter row: the line above it is the table's header, no longer the
            # paragraph's, and each row from here on is inline content of its own.
            header = run.pop()
            flush()
            run.append(header)
            flush()
            run.append(n)
            table = True
        else:
            table = False
            if breaks:
                flush()
            run.append(n)
            if breaks and not LIST_ITEM.match(line):
                flush()
        paragraph = not ends_paragraph(line, paragraph)
    flush()
    return code, raw, spanned, shown


def is_pipeline_line(line):
    """Whether `line` is a pipeline line: `**name@version**: ` and its steps, or the line the
    renderer prints for a Task whose plan is not retained."""
    return bool(PIPELINE.match(line.strip())) or line.strip() == UNKNOWN_PIPELINE


LINK_DEF = re.compile(r'^[ \t]{0,3}\[[^\]]+\]:[ \t]*\S')
INLINE_IMAGE = re.compile(r'!\[[^\]]*\](?:\([^)]*\)|\[[^\]]*\])')
INLINE_LINK = re.compile(r'\[([^\]]*)\](?:\([^)]*\)|\[[^\]]*\])')
SETEXT_UNDERLINE = re.compile(r'^[ \t]{0,3}(=+|-+)[ \t]*$')
LIST_MARKER = re.compile(r'^(?:[ \t]*>[ \t]?)*[ \t]*(?:[-+*]|\d{1,9}[.)])(?:[ \t]+\[[ xX]\])?(?:[ \t]+|$)')


class _HtmlProseParser(HTMLParser):
    """Collect visible text nodes from HTML block lines across multi-line tags and comments."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.has_prose = False

    def handle_data(self, data):
        if any(char.isalnum() for char in data):
            self.has_prose = True


def _visible_prose(text):
    """Return whether rendered Markdown inline text contains visible alphanumeric prose."""
    if LINK_DEF.match(text):
        return False
    # Strip leading list / GitHub task-list markers (e.g. `- [x]`, `1. [X]`, `1.`).
    text = LIST_MARKER.sub('', text)
    # Strip inline HTML tags and comments, then images (excluding alt text) and link destinations.
    for kind, start, end in reversed(list(inline(text))):
        if kind == 'html':
            text = text[:start] + text[end:]
    text = INLINE_IMAGE.sub('', text)
    text = INLINE_LINK.sub(r'\1', text)
    return any(char.isalnum() for char in unescape(text))


def section_problems(body):
    """Require visible prose in the level-two What and Why sections."""
    lines = body.splitlines()
    commented = set()
    code, raw, spanned, shown = unrendered(lines, commented)
    required = {'What': False, 'Why': False}
    section = None
    skip_next = False
    html_parser = None
    for n, (original, line) in enumerate(zip(lines, shown)):
        if skip_next:
            skip_next = False
            continue
        if n in code or n in raw or n in spanned:
            html_parser = None
            continue
        if original.strip() in (BEGIN, LINES_BEGIN, QUARANTINE_BEGIN):
            section = None
            html_parser = None
        elif ATX.match(original) and (heading := ATX.match(line)):
            html_parser = None
            if len(heading[1]) <= 2:
                title = re.sub(r'(?:^|[ \t]+)#+[ \t]*$', '', heading[2] or '').strip()
                section = title if heading[1] == '##' and title in required else None
        elif (line.strip() and n + 1 < len(lines)
              and (n + 1) not in (code | raw | spanned)
              and (underline := SETEXT_UNDERLINE.match(shown[n + 1]))):
            # Setext heading: `===` is level 1, `---` is level 2; do not count its title as prose.
            html_parser = None
            level = 1 if underline[1][0] == '=' else 2
            title = line.strip()
            section = title if level == 2 and title in required else None
            skip_next = True
        elif section and not required[section]:
            if line:
                html_parser = None
                required[section] = _visible_prose(line)
            elif not original.strip():
                html_parser = None
            elif n not in commented:
                # Rendered HTML block: parse statefully across lines for multi-line tags/comments.
                if html_parser is None:
                    html_parser = _HtmlProseParser()
                html_parser.feed(original + '\n')
                required[section] = html_parser.has_prose
        else:
            html_parser = None
    return [f'add visible prose under `## {title}`' for title, present in required.items()
            if not present]


def problems(body, *, afl_verified=False, enforce_post_e=False):
    """What is missing from `body`, as messages; an empty list passes."""
    text = body or ''
    lines = text.splitlines()
    marker = {n: line.strip() for n, line in enumerate(lines) if line.strip() in (BEGIN, END)}
    if enforce_post_e:
        has_v2 = AFL_REPORT_V2_BEGIN in text
        has_v1 = AFL_REPORT_V1_BEGIN in text
        if has_v1 and not has_v2:
            return [
                'E_LEGACY_REPORT_VERSION_INSUFFICIENT_POST_E: legacy afl-run-report@1 cannot '
                'establish the post-E 8-link chain; emit afl-run-report@2'
            ]
        if afl_verified and has_v2 and not marker:
            return []
        if marker and WAIVER_BEGIN not in text:
            return [
                'E_UNWAIVED_NATIVE_REPORT_FORBIDDEN: post-E af-task-report:v1 requires a '
                f'consumed `{WAIVER_BEGIN}` waiver block'
            ]
    if afl_verified and not marker:
        return []
    code, raw, spanned, shown = unrendered(lines)
    # A marker line that closes a comment still counts: it is the marker, not the comment.
    begins = [n for n, text in marker.items() if text == BEGIN and n not in code | raw]
    ends = [n for n, text in marker.items() if text == END and n not in code | raw]
    if not begins and not ends:
        if any(n in raw for n in marker):
            return ['the af task report block is inside a raw HTML block (<pre>, <script>, '
                    '<style> or <textarea>): GitHub shows it as literal text, or hides it, not '
                    'as the report. Paste it as plain text, outside any such element']
        if any(n in code for n in marker):
            return ['the af task report block is inside a code block (a ``` or ~~~ fence, or '
                    'indented four spaces): GitHub shows it as code, not as the report. Paste '
                    'it as plain text, outside any fence and without indenting it']
        return [f'no af task report block: the description has neither `{BEGIN}` nor `{END}`']
    if len(begins) > 1 or len(ends) > 1:
        return [f'{max(len(begins), len(ends))} af task report blocks: keep exactly one, '
                'covering every Task behind this change']
    if not begins:
        return [f'the af task report block has no begin marker `{BEGIN}`']
    if not ends:
        return [f'the af task report block has no end marker `{END}`']
    if ends[0] < begins[0]:
        return [f'the end marker `{END}` comes before the begin marker `{BEGIN}`']
    inside = range(begins[0] + 1, ends[0])
    found = block_problems([shown[n] for n in inside])
    # A pipeline line or a table line GitHub shows as code, as literal text, or hides, is said
    # apart.
    lost = [n for n in inside if is_pipeline_line(lines[n]) and not is_pipeline_line(shown[n])
            or cells(lines[n]) and not cells(shown[n])]
    if found and any(n in spanned for n in lost):
        found.insert(0, 'part of the af task report block is inside a code span (a ` or `` '
                     'string of backticks on a line above it, closed on a line below): GitHub '
                     'shows it as code, not as the report. Paste the block as plain text, with '
                     'no backticks around its lines')
    if found and any(n not in code | spanned for n in lost):
        found.insert(0, 'part of the af task report block is inside an HTML block, such as '
                     '<pre>, or an HTML comment: GitHub shows it as literal text, or hides it, '
                     'not as the report. Paste the block as plain text, outside any HTML element '
                     'or comment')
    if found and any(n in code for n in lost):
        found.insert(0, 'part of the af task report block is inside a code block (a ``` or ~~~ '
                     'fence, or indented four spaces): GitHub shows it as code, not as the '
                     'report. Paste the block as plain text, outside any fence and without '
                     'indenting it')
    return found


# Passing terminal outcomes under `finished/<outcome>` and non-passing standalone phases.
PASSING_FINISHED_OUTCOMES = frozenset({'verified', 'completed', 'accepted', 'passed'})
NON_PASSING_PHASES = frozenset({
    'planned', 'pending', 'running', 'waiting', 'abandoned', 'stopped', 'failed', 'error',
    'aborted', 'cancelled', 'canceled', 'expired', 'exhausted', 'interrupted', 'blocked',
    'refused', 'unsatisfied', 'needs_approval', 'gate_failed', 'check_failed',
    'changes_requested', 'reviewer_findings', 'provider_failed', 'execution_failed',
    'timed_out', 'timeout', 'budget_exhausted',
})
RECEIPT_FAILED_CHECKS = re.compile(r'^Checks:\s*.*\b([1-9]\d*)\s+failed\b', re.IGNORECASE)
BLOCKING_FINDINGS = re.compile(r'\b([1-9]\d*)\s+(?:blocker|major)\b', re.IGNORECASE)


def failing_outcome(text):
    """Return the first non-passing native Task state label in `text`, else None."""
    for part in text.split(','):
        cleaned = part.strip()
        if not cleaned:
            continue
        status = cleaned.lower().split(':', 1)[0].strip()
        segments = [seg.strip() for seg in status.split('/') if seg.strip()]
        if not segments:
            continue
        if segments[0] == 'finished':
            if len(segments) < 2 or segments[1] not in PASSING_FINISHED_OUTCOMES:
                return cleaned
        elif any(seg in NON_PASSING_PHASES for seg in segments):
            return cleaned
    return None


def receipt_problems(preamble):
    """Refuse a `#### Receipt` summary whose Outcome, Checks, or Unresolved findings failed."""
    found = []
    in_receipt = False
    for raw_line in preamble:
        stripped = raw_line.strip()
        if stripped.startswith('#'):
            in_receipt = stripped.lstrip('#').strip().lower() == 'receipt'
            continue
        if not in_receipt or not stripped:
            continue
        if stripped.startswith('Outcome:'):
            outcome = visible(stripped.split(':', 1)[1])
            if failing_outcome(outcome):
                found.append(f'the af task report Receipt reports a non-passing outcome '
                             f'(`{outcome}`)')
        elif RECEIPT_FAILED_CHECKS.match(stripped):
            found.append(f'the af task report Receipt reports failed checks (`{stripped}`)')
        elif stripped.startswith('Unresolved findings:'):
            findings = visible(stripped.split(':', 1)[1])
            if BLOCKING_FINDINGS.search(findings):
                found.append(f'the af task report Receipt reports unresolved blocking/major '
                             f'findings (`{findings}`)')
    return found


def block_problems(block):
    """What is missing from the lines between the markers, as GitHub shows them, as messages;
    an empty list passes."""
    found, header = [], None
    for n, line in enumerate(block):
        row = cells(line)
        if row and len(set(row) & set(COLUMNS)) >= 3:
            header = n
            break
    if not any(is_pipeline_line(line) for line in block[:header]):
        found.append('the af task report block has no pipeline line before its round table: '
                     'expected a line like `**name@version**: implement (...) → gate (...)`')
    found.extend(receipt_problems(block))
    if header is None:
        found.append('the af task report block has no round table: expected a header row with '
                     + ', '.join(COLUMNS))
        return found
    names = cells(block[header])
    width = len(COLUMNS)
    if names != COLUMNS:
        missing = list((Counter(COLUMNS) - Counter(names)).elements())
        extra = list((Counter(names) - Counter(COLUMNS)).elements())
        if missing:
            found.append('the round table is missing the column'
                         + ('s ' if len(missing) > 1 else ' ') + ', '.join(missing))
        if extra:
            found.append('the round table has the extra column'
                         + ('s ' if len(extra) > 1 else ' ') + ', '.join(extra)
                         + f': the v1 header has exactly {width}')
        if not missing and not extra:
            found.append('the round table columns are out of order: the v1 header is '
                         + ' | '.join(COLUMNS))
    rows = []
    below = cells(block[header + 1]) if header + 1 < len(block) else None
    separator = is_separator(below)
    if not separator:
        found.append('the round table header is not followed by its `| --- |` separator row')
    elif len(below) != width:
        found.append(f'the round table separator row has {plural(len(below), "cell", "cells")}'
                     f', but the header has {width}: one `| --- |` per column')
        separator = False
    else:
        # GitHub renders every line up to the first blank one as a row, outer `|` or not.
        for line in block[header + 2:]:
            if not line.strip():
                break
            rows.append((line.strip(), split(line)[0]))
    if not separator:
        return found
    task = COLUMNS.index('Task')
    total = rows[-1] if rows and len(rows[-1][1]) == width else None
    if total is None or not visible(total[1][task]).startswith(TOTAL):
        found.append(f'the round table has no `{TOTAL}` row: its last row must be the totals '
                     f'row, whose Task cell starts with `{TOTAL}`')
        total = None
    rounds = rows[:-1] if total else rows
    if not rounds:
        found.append('the round table has no round row')
    required = [(COLUMNS.index(column), column) for column in REQUIRED]
    for number, (line, row) in enumerate(rounds, 1):
        if len(row) == 1 and width > 1:
            found.append(f'round row {number} of the round table is a one-cell placeholder '
                         f'(`{line}`), not a round row with {width} cells')
        elif len(row) != width:
            found.append(f'round row {number} of the round table has '
                         f'{plural(len(row), "cell", "cells")}, but the header has {width}: '
                         f'`{line}`')
        else:
            empty = [column for index, column in required if not visible(row[index])]
            if empty:
                found.append(f'round row {number} of the round table has an empty '
                             + ', '.join(empty) + (' cell' if len(empty) == 1 else ' cells')
                             + ' (an HTML comment shows nothing)')
    if rounds and len(rounds[-1][1]) == width:
        last_row = rounds[-1][1]
        last_outcome = visible(last_row[COLUMNS.index('Outcome')])
        if failing_outcome(last_outcome):
            found.append(f'the final round of the af task report did not pass (`{last_outcome}`): '
                         'resolve the failing gate or review findings and re-run verification')
        last_findings = visible(last_row[COLUMNS.index('Findings')])
        if 'gate failed' in last_findings.lower():
            found.append(f'the final round of the af task report reports a failed gate '
                         f'(`{last_findings}`)')
    return found


def pr_lines():
    """The `pr-lines.py` module beside this script: the block's renderer and parser."""
    spec = importlib.util.spec_from_file_location('pr_lines', Path(__file__).with_name('pr-lines.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def marked(body, begin, end, name, commented=False):
    """The one block of `body` between the markers `begin` and `end`, as (content, problems,
    absent): `content` the non-blank lines GitHub shows between the markers, `problems` what is
    wrong with the markers or what they hold, and `absent` why no marker counts (None when one
    does). A marker counts only as text GitHub renders as Markdown: not in a code block or a raw
    HTML block, and with `commented`, not inside an HTML comment or a tag's quoted attribute
    value either. `name` names the block in the messages."""
    lines = (body or '').splitlines()
    hidden_markers = set() if commented else None
    code, raw, spanned, shown = unrendered(lines, hidden_markers)
    marker = {n: line.strip() for n, line in enumerate(lines) if line.strip() in (begin, end)}
    uncounted = code | raw | (hidden_markers or set())
    begins = [n for n, text in marker.items() if text == begin and n not in uncounted]
    ends = [n for n, text in marker.items() if text == end and n not in uncounted]
    if not begins and not ends:
        if any(n in raw for n in marker):
            return None, [], (f'the {name} block is inside a raw HTML block (<pre>, <script>, '
                              '<style> or <textarea>): GitHub shows it as literal text, or hides '
                              'it. Paste it as plain text, outside any such element')
        if any(n in code for n in marker):
            return None, [], (f'the {name} block is inside a code block (a ``` or ~~~ fence, or '
                              'indented four spaces): GitHub shows it as code. Paste it as plain '
                              'text, outside any fence and without indenting it')
        if marker:
            return None, [], (f'the {name} block is inside an HTML comment: GitHub hides it. '
                              'Paste it as plain text, outside any comment')
        return None, [], f'no {name} block: the description has neither `{begin}` nor `{end}`'
    if len(begins) > 1 or len(ends) > 1:
        return None, [f'{max(len(begins), len(ends))} {name} blocks: keep exactly one'], None
    if not begins:
        return None, [f'the {name} block has no begin marker `{begin}`'], None
    if not ends:
        return None, [f'the {name} block has no end marker `{end}`'], None
    if ends[0] < begins[0]:
        return None, [f'the end marker `{end}` comes before the begin marker `{begin}`'], None
    inside = range(begins[0] + 1, ends[0])
    if any(lines[n].strip() and not shown[n].strip() for n in inside):
        return None, [f'part of the {name} block is inside a code block, an HTML block or an '
                      'HTML comment: GitHub does not show it as text. Paste the block as plain '
                      'text, outside any fence, element or comment'], None
    return [shown[n] for n in inside if shown[n].strip()], [], None


def lines_problems(body, expected=None):
    """What is wrong with the lines added block of `body`, as messages; an empty list passes.
    `expected` is the block's body the pull request's commits give (`pr-lines.render`), or None
    to check the block's shape alone."""
    tool = pr_lines()
    content, found, absent = marked(body, LINES_BEGIN, LINES_END, 'lines added')
    if absent:
        return [absent]
    if found:
        return found
    if not content:
        return ['the lines added block is empty: it holds the title `**Lines added: '
                '<figure>**` and the table that `scripts/pr-lines.py` prints']
    parsed, problem = tool.parse(content)
    if parsed is None:
        return [f'the lines added block is not what `scripts/pr-lines.py` prints: {problem}']
    if expected is not None:
        wanted, _ = tool.parse(expected.splitlines())
        if wanted != parsed:
            return ['the lines added block is not that of this pull request\'s commits; '
                    'replace it with:\n' + expected]
    return []


def markers(lines, begin, end):
    """The indexes of the lines of `lines` that are the marker `begin` or `end` as GitHub renders
    them, as (begins, ends): a marker line inside a code block or a raw HTML block is text."""
    code, raw, _, _ = unrendered(lines)
    found = {n: line.strip() for n, line in enumerate(lines) if n not in code | raw}
    return ([n for n, text in found.items() if text == begin],
            [n for n, text in found.items() if text == end])


def refresh(body, expected):
    """`body` with its lines added block holding `expected` (`pr-lines.render`), or None when
    the block has no one place: more than one lines block, or a marker without its pair.

    The text between the one pair of lines markers is replaced, the markers kept; a description
    without them gets the whole block after a blank line right after the Task report's end
    marker, or at its end when it has not exactly one such marker. Every other character of
    `body` is kept, its line endings included; the new lines end as the line they follow does."""
    body = body or ''
    kept = body.splitlines(keepends=True)
    lines = body.splitlines()
    begins, ends = markers(lines, LINES_BEGIN, LINES_END)

    def ending(n):
        return kept[n][len(lines[n]):] or ('\r\n' if '\r\n' in body else '\n')

    if len(begins) == 1 and len(ends) == 1 and begins[0] < ends[0]:
        nl = ending(begins[0])
        rendered = [line + nl for line in expected.split('\n')]
        return ''.join(kept[:begins[0] + 1] + rendered + kept[ends[0]:])
    if begins or ends:
        return None
    _, report_ends = markers(lines, BEGIN, END)
    if len(report_ends) == 1:
        at = report_ends[0]
        nl = ending(at)
        head = kept[:at] + [lines[at] + nl]
        rest = kept[at + 1:]
    else:
        nl = ending(len(kept) - 1) if kept else '\n'
        head = kept[:-1] + [lines[-1] + nl] if kept else []
        rest = []
    block = [LINES_BEGIN + nl] + [line + nl for line in expected.split('\n')] + [LINES_END + nl]
    if head and head[-1].strip():
        block.insert(0, nl)
    if rest and rest[0].strip():
        block.append(nl)
    return ''.join(head + block + rest)


def pr_quarantine():
    """The `pr-quarantine.py` module beside this script: the block's renderer and parser."""
    spec = importlib.util.spec_from_file_location(
        'pr_quarantine', Path(__file__).with_name('pr-quarantine.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def quarantine_problems(body, compared=False, expected=None):
    """What is wrong with the quarantine block of `body`, as messages; an empty list passes.
    With `compared`, `expected` is the block's body the pull request's commits give
    (`pr-quarantine.render`), None when they add no quarantined test; without it, a block
    present is checked for its shape alone."""
    tool = pr_quarantine()
    content, found, absent = marked(body, QUARANTINE_BEGIN, QUARANTINE_END, 'quarantine',
                                    commented=True)
    paste = ('; this pull request\'s commits add quarantined tests, so paste this block, both '
             'markers included, into the `Test quarantine` section:\n' + tool.block(expected)
             if compared and expected is not None else '')
    if compared and expected is None:
        if absent:
            return []
        return ['no quarantined tests are added: remove the af-pr-quarantine block']
    if absent:
        return [absent + paste] if paste else []
    if found:
        return [found[0] + paste]
    if not content:
        return ['the quarantine block is empty: it holds the title `**Quarantined tests added: '
                'N**` and the table that `scripts/pr-quarantine.py` prints' + paste]
    parsed, problem = tool.parse(content)
    if parsed is None:
        return ['the quarantine block is not what `scripts/pr-quarantine.py` prints: '
                + problem + paste]
    if compared and tool.parse(expected.splitlines())[0] != parsed:
        return ['the quarantine block is not that of this pull request\'s commits' + paste]
    return []


def exemption(event):
    """Why `event`'s pull request needs no block, or None."""
    pull = (event or {}).get('pull_request') or {}
    author = ((pull.get('user') or {}).get('login') or '')
    head = pull.get('head') or {}
    branch = head.get('ref') or ''
    # Anyone can name a fork's branch `release/…`: only the base repository's own counts.
    head_repo = (head.get('repo') or {}).get('full_name') or ''
    base_repo = ((pull.get('base') or {}).get('repo') or {}).get('full_name') or ''
    if author in EXEMPT_AUTHORS:
        return f'opened by {author}'
    if branch.startswith(EXEMPT_BRANCH_PREFIX) and head_repo and head_repo == base_repo:
        return f'a release pull request from {branch}'
    return None


def preflight(body, repo, refs):
    """Validate a private copy against pinned local commits and leave the passing copy for use."""
    env = dict(os.environ, GIT_NO_LAZY_FETCH='1', GIT_ALLOW_PROTOCOL='')
    commits = []
    for label, ref in zip(('BASE', 'HEAD'), refs):
        result = subprocess.run(
            ['git', '-C', str(repo), 'rev-parse', '--verify', '--end-of-options', ref + '^{commit}'],
            env=env, capture_output=True, text=True, check=False)
        if result.returncode:
            print(f'PR preflight: {label} must resolve to a local commit', file=sys.stderr)
            return 1
        commits.append(result.stdout.strip())

    data = body.read_bytes()
    directory = Path(tempfile.mkdtemp(prefix='af-pr-preflight-'))
    original = directory / 'input.md'
    prepared = directory / 'body.md'
    passed = False
    checker = [sys.executable, '-IB', str(Path(__file__).resolve()),
               '--repo', str(repo), '--diff', *commits]
    try:
        original.write_bytes(data)
        refresh_run = subprocess.run(
            [*checker, f'--body={original}', '--refresh-into', str(prepared)],
            env=env, stdout=subprocess.PIPE, check=False)
        if refresh_run.returncode:
            return refresh_run.returncode
        if not prepared.exists():
            original.replace(prepared)
        strict_run = subprocess.run([*checker, f'--body={prepared}'], env=env, check=False)
        passed = strict_run.returncode == 0
        if passed:
            print(f'PR preflight: validated copy at {prepared}')
        return strict_run.returncode
    finally:
        original.unlink(missing_ok=True)
        if not passed:
            prepared.unlink(missing_ok=True)
            directory.rmdir()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    source = parser.add_mutually_exclusive_group()
    source.add_argument('--event', type=Path, help='pull request event payload (JSON)')
    source.add_argument('--body', type=Path, help='a pull request description (Markdown)')
    parser.add_argument('--afl-verified', action='store_true',
                        help='the trusted read-only job verified this description’s signed '
                             'AFL run report')
    parser.add_argument('--repo', type=Path, default=Path('.'),
                        help='the repository the lines added are counted in (default: .)')
    parser.add_argument('--diff', nargs=2, metavar=('BASE', 'HEAD'),
                        help='count the lines added from BASE...HEAD (with --body; an event '
                             'names its own commits)')
    parser.add_argument('--no-diff', action='store_true',
                        help='check the shape of the lines added block, and of a quarantine '
                             'block present, only')
    parser.add_argument('--refresh-into', type=Path, metavar='FILE',
                        help='when the lines added block is stale or absent, write the '
                             'description with the block of the commits to FILE and pass')
    parser.add_argument('--preflight', action='store_true',
                        help='prepare and strictly validate a separate local body copy')
    parser.add_argument('--enforce-post-e', action='store_true',
                        help='enforce ADR-0271 post-E cutover rules (require afl-run-report@2 '
                             'or waived af-task-report:v1 with af-gap-waiver:v1)')
    args = parser.parse_args(argv)
    if args.preflight:
        if args.body is None or not args.body.is_file():
            parser.error('--preflight needs --body FILE naming an existing file')
        if not args.diff or args.no_diff or args.afl_verified or args.refresh_into:
            parser.error('--preflight needs --diff BASE HEAD and uses only local body evidence')
        try:
            return preflight(args.body, args.repo, args.diff)
        except (OSError, ValueError) as error:
            parser.exit(1, f'PR preflight: {error}\n')
    if args.refresh_into and args.no_diff:
        parser.error('--refresh-into renders the block from the commits: drop --no-diff')
    if args.refresh_into and args.body is not None and not args.diff:
        parser.error('--refresh-into with --body needs the commits: give --diff BASE HEAD')
    base = head = None
    if args.body is not None:
        # Read as written, `\r\n` included: a refreshed description keeps its line endings.
        with open(args.body, encoding='utf-8', newline='') as file:
            body = file.read()
        if args.diff:
            base, head = args.diff
    else:
        path = args.event or os.environ.get('GITHUB_EVENT_PATH')
        if not path:
            parser.error('give --event PATH, --body FILE or set GITHUB_EVENT_PATH')
        event = json.loads(Path(path).read_text(encoding='utf-8'))
        if why := exemption(event):
            print(f'af task report: not required, {why}')
            return 0
        pull = event.get('pull_request') or {}
        body = pull.get('body') or ''
        base = (pull.get('base') or {}).get('sha')
        head = (pull.get('head') or {}).get('sha')
    found = problems(body, afl_verified=args.afl_verified, enforce_post_e=args.enforce_post_e)
    if not found:
        if args.afl_verified:
            print('af task report: satisfied by the verified signed AFL run report')
        else:
            print('af task report: the description carries one well-formed block')
    for problem in found:
        print(f'af task report: {problem}', file=sys.stderr)
    if found:
        print(f'af task report: {HOW}', file=sys.stderr)
    sections_found = section_problems(body)
    for problem in sections_found:
        print(f'PR description: {problem}', file=sys.stderr)
    expected, lines_found = None, []
    if base and head and not args.no_diff:
        tool = pr_lines()
        try:
            expected = tool.render_entries(tool.numstat(args.repo, base, head))
        except subprocess.CalledProcessError as error:
            lines_found.append(f'could not count the lines added: git diff {base}...{head} '
                               f'failed in {args.repo}: '
                               f'{error.stderr.decode("utf-8", "replace").strip()}')
    if not lines_found:
        lines_found = lines_problems(body, expected)
    # The quarantine block is judged before a refresh: a description that fails it is not
    # written back, whatever its lines block.
    quarantine = pr_quarantine()
    compared, wanted, quarantine_found = False, None, []
    if base and head and not args.no_diff:
        try:
            wanted, compared = quarantine.render(base, head, args.repo), True
        except quarantine.QuarantineError as error:
            quarantine_found.append(f'could not read the quarantined tests added: {error}')
    if not quarantine_found:
        quarantine_found = quarantine_problems(body, compared, wanted)
    if args.refresh_into and lines_found and expected is not None and not found \
            and not quarantine_found and not sections_found:
        refreshed = refresh(body, expected)
        # The replacement must keep the prose and report visible and render the new block.
        if refreshed is not None and not problems(refreshed, afl_verified=args.afl_verified,
                                                  enforce_post_e=args.enforce_post_e) \
                and not section_problems(refreshed) \
                and not lines_problems(refreshed, expected):
            absent = markers(body.splitlines(), LINES_BEGIN, LINES_END) == ([], [])
            with open(args.refresh_into, 'w', encoding='utf-8', newline='') as file:
                file.write(refreshed)
            print('lines added: '
                  + ('the description has no block' if absent
                     else 'the block is not that of this pull request\'s commits')
                  + f'; wrote the description with the block of its commits to '
                    f'{args.refresh_into}')
            return 0
        lines_found.append('the description was not refreshed: '
                           + ('the check replaces only the text between one pair of lines added '
                              'markers, or inserts the block where the description has none'
                              if refreshed is None else
                              'the resulting description would not pass the checks'))
    if not lines_found:
        print('lines added: the description carries one well-formed block'
              + ('; the figures match the pull request\'s commits' if expected is not None
                 else '; the figures were not compared with any commits'))
    for problem in lines_found:
        print(f'lines added: {problem}', file=sys.stderr)
    if lines_found and expected is not None and not any('replace it with' in problem
                                                        for problem in lines_found):
        # A block that is absent or misshapen is refused with the block to paste too.
        print(f'lines added: the block of this pull request\'s commits, to paste:\n'
              f'{LINES_BEGIN}\n{expected}\n{LINES_END}', file=sys.stderr)
    if lines_found:
        print(f'lines added: {pr_lines().HOW}', file=sys.stderr)
    if not quarantine_found:
        if not compared:
            present = marked(body, QUARANTINE_BEGIN, QUARANTINE_END, 'quarantine',
                             commented=True)[2] is None
            print('test quarantine: ' + ('the description carries one well-formed block'
                                         if present else 'the description carries no block')
                  + '; it was not compared with any commits, so whether one is needed was not '
                  'checked')
        elif wanted is None:
            print('test quarantine: the pull request\'s commits add no quarantined test, and the '
                  'description carries no block')
        else:
            print('test quarantine: the description carries one well-formed block; it matches '
                  'the pull request\'s commits')
    for problem in quarantine_found:
        print(f'test quarantine: {problem}', file=sys.stderr)
    if quarantine_found:
        print(f'test quarantine: {quarantine.HOW}', file=sys.stderr)
    return 1 if found or lines_found or quarantine_found or sections_found else 0


if __name__ == '__main__':
    sys.exit(main())
