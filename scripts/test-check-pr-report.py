#!/usr/bin/env python3
"""Exercise `check-pr-report.py` through its real entry, offline (ADR-0142).

The valid block is `fixtures/task-report/report.md`: the `af task report` renderer's output for
a test Store, which `crates/af` checks it still prints. So the checker and the renderer cannot
drift apart: a renderer change fails there, a checker change that refuses the block fails here.

The quarantine block (ADR-0268, amended 2026-10-30) is proven on temporary git repositories:
`scripts/pr-quarantine.py` renders it and the check compares it with the commits it names.
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / 'scripts' / 'check-pr-report.py'
QUARANTINE = ROOT / 'scripts' / 'pr-quarantine.py'
BLOCK = (ROOT / 'fixtures' / 'task-report' / 'report.md').read_text(encoding='utf-8')
TEMPLATE = (ROOT / '.github' / 'PULL_REQUEST_TEMPLATE.md').read_text(encoding='utf-8')
HOW = 'af task report TASK_ID'
COLUMNS = ['Round', 'Task', 'Outcome', 'Findings', 'Tokens', 'Active']
# Issue #193: the type 6 names of GFM 0.29 and CommonMark 0.31 together, each with whether
# GitHub rendered the pipeline line when the name's open tag sat on the line under an `Intro`
# paragraph line right above it, as GitHub's markdown API rendered the renderer fixture (the
# round table rendered in every case). Every name but one is a type 6 tag on GitHub: it
# interrupts the paragraph, and its block, up to the blank line, holds the pipeline line.
# `search`, which only CommonMark 0.31 lists, is a type 7 tag there, which cannot; `source`,
# which only GFM 0.29 lists, is type 6.
TYPE6_AUDIT = {
    **dict.fromkeys((
        'address', 'article', 'aside', 'base', 'basefont', 'blockquote', 'body', 'caption',
        'center', 'col', 'colgroup', 'dd', 'details', 'dialog', 'dir', 'div', 'dl', 'dt',
        'fieldset', 'figcaption', 'figure', 'footer', 'form', 'frame', 'frameset', 'h1', 'h2',
        'h3', 'h4', 'h5', 'h6', 'head', 'header', 'hr', 'html', 'iframe', 'legend', 'li', 'link',
        'main', 'menu', 'menuitem', 'nav', 'noframes', 'ol', 'optgroup', 'option', 'p', 'param',
        'section', 'source', 'summary', 'table', 'tbody', 'td', 'tfoot', 'th', 'thead', 'title',
        'tr', 'track', 'ul'), False),
    'search': True,
}
assert len(TYPE6_AUDIT) == 63, len(TYPE6_AUDIT)


LINES = '<!-- af-pr-lines:v1 -->\n**Lines added: none**\n<!-- /af-pr-lines -->\n'
INTRO = '## What\n\nPaginate the listing.\n\n## Why\n\nLarge listings time out.\n\n'
TAIL = '\n## Lines added\n\n' + LINES + '\n## Checklist\n\n- [x] `make check` passes locally.\n'


def description(block, lines=None):
    """A description carrying the report `block` and the lines block (`LINES`, or `lines`)."""
    tail = TAIL if lines is None else TAIL.replace(LINES, lines)
    return INTRO + '## af task report\n\n' + block + tail


def right_after(lead, block):
    """A description whose `block` follows `lead` with no blank line between."""
    return INTRO + lead + block + TAIL


def event(body, author='contributor', branch='af/paginate', head_repo='owner/afactory'):
    """A pull request event into `owner/afactory`, from `head_repo` (None: a deleted fork)."""
    return {'action': 'edited', 'pull_request': {
        'body': body, 'user': {'login': author},
        'head': {'ref': branch, 'repo': head_repo and {'full_name': head_repo}},
        'base': {'ref': 'main', 'repo': {'full_name': 'owner/afactory'}}}}


def check(payload, *, as_body=False, afl_verified=False):
    """Run the script on an event payload (or a bare body) and return (exit code, output)."""
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / ('body.md' if as_body else 'event.json')
        path.write_text(payload if as_body else json.dumps(payload), encoding='utf-8')
        flag = '--body' if as_body else '--event'
        args = ['--afl-verified'] if afl_verified else []
        result = subprocess.run([sys.executable, '-I', str(SCRIPT), flag, str(path), *args],
                                capture_output=True, text=True, env={})
        return result.returncode, result.stdout + result.stderr


def line_starting(text, prefix):
    return next(line for line in text.splitlines() if line.startswith(prefix))


def sections():
    """The report and lines blocks are valid in every section-specific case."""
    valid = description(BLOCK)
    template_intro = TEMPLATE.split('## af task report', 1)[0]
    existing = {'What': 'Paginate the listing.', 'Why': 'Large listings time out.'}
    cases = 0
    for title, prose in existing.items():
        heading = f'## {title}'
        stub = template_intro.split(heading + '\n\n', 1)[1].split('\n\n', 1)[0]
        for replacement in ['', ' \t', stub, '<!-- guidance\n\nmore guidance -->',
                            '### A heading alone', '```\nexample\n```', '&nbsp;',
                            '[](https://example.com)', '[issue]: https://example.com',
                            'Other section\n===', 'Other section\n---',
                            '<div><!-- hidden explanation\n--></div>',
                            '<div title="\nexplanation">\n</div>',
                            '<div title="a > b"></div>',
                            '![Explanation](https://example.com/image.png)',
                            '![Explanation][img]',
                            '[![Explanation](https://example.com/a.png)](https://example.com)',
                            '- [x]', '- [ ]', '* [X]', '1. [x]', '1.',
                            '<!-- guidance -->\n\n## Elsewhere\n\nUnrelated prose.']:
            body = valid.replace(prose, replacement)
            code, said = check(event(body))
            assert code == 1 and f'add visible prose under `{heading}`' in said, said
            cases += 1
        for replacement in ['', '<!--\n' + heading + '\nHidden prose.\n-->\n\n',
                            '```markdown\n' + heading + '\nExample prose.\n```\n\n']:
            body = valid.replace(heading + '\n\n' + prose + '\n\n', replacement)
            code, said = check(body, as_body=True)
            assert code == 1 and f'add visible prose under `{heading}`' in said, said
            cases += 1
    for body in [valid,
                 valid.replace('Paginate the listing.', '<p>Paginate the listing.</p>')
                      .replace('Large listings time out.', '[Issue 1334](https://example.com)'),
                 valid.replace('Paginate the listing.', '- [x] Paginate the listing.')
                      .replace('Large listings time out.', '<div><!-- hidden -->Avoid timeouts.</div>'),
                 valid.replace('<!-- af-task-report:v1 -->', '<https://example.com>\n<!-- af-task-report:v1 -->'),
                 valid.replace(INTRO, template_intro
                                     .replace('## What\n\n', '## What ##\n\n- Paginate.\n\n')
                                     .replace('## Why\n\n', '## Why\n\nAvoid timeouts.\n\n'))]:
        code, said = check(event(body))
        assert code == 0, said
        cases += 1
    # An envelope marker cannot bypass What/Why, regardless of the PR's origin.
    spoofed = '<!-- afl-run-report@1 fake -->\n' + BLOCK + '\n' + LINES
    for payload in [event(spoofed),
                    event(spoofed, branch='af-publication/abc', head_repo='fork/afactory'),
                    event(spoofed, branch='af-publication/abc')]:
        code, said = check(payload)
        assert code == 1 and 'add visible prose under `## What`' in said, said
        cases += 1
    return cases


def verified_afl():
    """A trusted verdict substitutes only for the absence of a legacy block."""
    signed = '<!-- afl-run-report@1 fixture -->\n'
    body = signed + '\n' + INTRO + LINES
    for as_body in (False, True):
        code, said = check(body if as_body else event(body, branch='af-publication/abc'),
                           as_body=as_body, afl_verified=True)
        assert code == 0 and 'satisfied by the verified signed AFL run report' in said, said
    code, said = check(event(body))
    assert code == 1 and 'no af task report block' in said, said
    code, said = check(event(body + BLOCK), afl_verified=True)
    assert code == 0, said
    cases = [
        (body + '<!-- af-task-report:v1 -->\n', 'no end marker'),
        (body + '<!-- af-task-report:v1 -->\n<!-- /af-task-report -->\n', 'no pipeline line'),
        (body + BLOCK + '\n' + BLOCK, '2 af task report blocks'),
        (body + '\n```\n' + BLOCK + '\n```\n', 'inside a code block'),
        (signed + '\n' + INTRO, 'no lines added block'),
        (body.replace('## What', '## Change'), 'add visible prose under `## What`'),
        (body.replace('Large listings time out.', ''), 'add visible prose under `## Why`'),
        (body + QBEGIN + '\n' + QEND + '\n', 'the quarantine block is empty'),
    ]
    for invalid, diagnostic in cases:
        code, said = check(event(invalid, branch='af-publication/abc'), afl_verified=True)
        assert code == 1 and diagnostic in said, said
    return 4 + len(cases)


def main():
    header = line_starting(BLOCK, '| Round |')
    separator = line_starting(BLOCK, '| ---: |')
    table = BLOCK.split(separator + '\n', 1)[1].split('\n\n', 1)[0].splitlines()
    rows, total = table[:-1], table[-1]
    assert rows and total.startswith('|  | Total: '), BLOCK
    main_table = '\n'.join([header, separator] + table) + '\n'
    pipeline = line_starting(BLOCK, '**')
    prefix, steps = pipeline.split('**: ', 1)
    steps_in_code = prefix + '**: `' + steps + '`'
    begin, end = '<!-- af-task-report:v1 -->', '<!-- /af-task-report -->'
    empty_table = BLOCK
    for row in rows:
        empty_table = empty_table.replace(row + '\n', '')
    round_cells = rows[0][2:-2].split(' | ')

    def with_row(row):
        """The block with its first round row replaced by `row`."""
        return BLOCK.replace(rows[0] + '\n', row + '\n')

    def after_row(row):
        """The block with `row` added after its first round row."""
        return BLOCK.replace(rows[0] + '\n', rows[0] + '\n' + row + '\n')

    def cells_with(index, value):
        """The first round row with its cell `index` replaced by `value`."""
        changed = list(round_cells)
        changed[index] = value
        return '| ' + ' | '.join(changed) + ' |'

    def indented(text, prefix):
        return ''.join(prefix + line if line.strip() else line
                       for line in text.splitlines(keepends=True))

    def with_unknown_usage(block):
        """The block with `(+1 unknown)` after the first round row's and the totals row's
        Tokens, as the renderer prints a charged total beside unknown usage (ADR-0143)."""
        tokens = COLUMNS.index('Tokens')
        row = cells_with(tokens, round_cells[tokens] + ' (+1 unknown)')
        totals = [cell.strip() for cell in total.strip().strip('|').split('|')]
        totals[tokens] += ' (+1 unknown)'
        return block.replace(rows[0] + '\n', row + '\n').replace(
            total, '| ' + ' | '.join(totals) + ' |')

    unknown_pipeline = '**unknown pipeline**: not retained'
    # Four-space-indented lines right after a block that ends a paragraph are code.
    four = indented(BLOCK, '    ')

    # GitHub renders a line without its leading or trailing `|` as a row of the table too.
    unopened_short = ' | '.join(round_cells[:-1]) + ' |'
    unclosed_short = '| ' + ' | '.join(round_cells[:-1])

    passing = {
        'the renderer fixture': event(description(BLOCK)),
        'multi-round recovery after failed gate': event(description(BLOCK.replace(
            rows[0] + '\n',
            '| 1 | pagination-cli | finished/gate_failed/check_failed | gate failed | 0 | 1.0s |\n'
            + '| 2 | pagination-cli | finished/verified | 1 minor | 0 | 1.9s |\n'))),
        'passing Receipt summary': event(description(BLOCK.replace(
            '### af task report\n\n',
            '### af task report\n\n#### Receipt\nOutcome: finished/verified\n'
            'Checks: 2 passed, 0 failed, 0 skipped\n'
            'Unresolved findings: 0 blocker, 0 major, 1 minor\n\n'))),
        'verified Task with historical findings resolved': event(description(
            with_row(cells_with(3, '1 major')).replace(
                '### af task report\n\n',
                '### af task report\n\n#### Receipt\nOutcome: finished/verified\n'
                'Checks: 2 passed, 0 failed, 0 skipped\n'
                'Unresolved findings: 0 blocker, 0 major, 0 minor\n\n'))),
        'CRLF line endings': event(description(BLOCK).replace('\n', '\r\n')),
        'a Dependabot pull request without a block': event('Bumps serde.', 'dependabot[bot]'),
        'a release pull request without a block': event(None, branch='release/0.12.0'),
        # GitHub keeps an escaped or encoded pipe inside its cell.
        'an escaped pipe in a cell': event(description(with_row(cells_with(2, 'a\\|b')))),
        'an encoded pipe in a cell': event(description(with_row(cells_with(2, 'a&#124;b')))),
        'a six-cell row without outer pipes': event(description(with_row(
            ' | '.join(round_cells)))),
        'a six-cell row without outer pipes after a row': event(description(after_row(
            ' | '.join(round_cells)))),
        'a comment beside visible text in a cell': event(description(with_row(
            cells_with(1, '<!--x--> ' + round_cells[1])))),
        # A fenced example elsewhere in the description is not the block, and does not count.
        'a fenced example beside the block': event(description(
            '```markdown\n' + BLOCK + '```\n\n' + BLOCK)),
        'a fence that only mentions backticks in its text': event(description(
            'Run `af task report` and paste ``` its output:\n\n' + BLOCK)),
        # A Tokens cell with Attempts whose usage is unknown (ADR-0143), in a round row and in
        # the totals row.
        'Tokens cells with unknown usage': event(description(with_unknown_usage(BLOCK))),
        # The line the renderer prints for a Task whose plan is not retained.
        'the unknown-pipeline line': event(description(BLOCK.replace(
            pipeline, unknown_pipeline))),
        'the unknown-pipeline line beside a pipeline line': event(description(BLOCK.replace(
            pipeline + '\n', pipeline + '\n\n' + unknown_pipeline + '\n'))),
        # A line indented inside an HTML block is not code; the block ends at a blank line.
        'an indented line inside an HTML block': event(description(
            '<div>\n    an indented note\n</div>\n\n' + BLOCK)),
        # An ordered item that does not start at 1 cannot interrupt a paragraph, so the block
        # right after it is a paragraph line, not a list item's: it still counts.
        'the block after a paragraph line that reads like an item': event(right_after(
            'The Tasks ran in\n2024. These are they:\n\n', BLOCK)),
        # Issue #193: a raw HTML block closed before the block hides only its own lines, and
        # an element that does not stop Markdown rendering, such as `<details>`, hides nothing.
        'the block after a closed multi-line pre': event(description(
            '<pre>\naf task report T1\n</pre>\n\n' + BLOCK)),
        'the block after a pre closed on its line': event(right_after(
            '<pre>af task report T1</pre>\n', BLOCK)),
        'the block inside a details element': event(description(
            '<details>\n<summary>af task report</summary>\n\n' + BLOCK + '\n</details>\n')),
        # A raw block ends at the closing tag of any of the four names, not only its own.
        'the block after a script closed by </pre>': event(description(
            '<script>\n</pre>\n\n' + BLOCK)),
        'the block after a textarea closed by </pre>': event(description(
            '<textarea>\n</pre>\n\n' + BLOCK)),
        'the block after a pre closed by </textarea>': event(description(
            '<pre>\n</textarea>\n\n' + BLOCK)),
        # A comment left open above the block closes at the begin marker's `-->`: the block
        # renders after it.
        'a comment left open above the block': event(right_after(
            '<!-- paste the report below\n', BLOCK)),
        # A tag nested in an HTML block does not change where that block ends (CommonMark
        # 4.6): this `<pre>` opens no raw block, the `<div>` ends at the block's first blank
        # line, and GitHub renders the pipeline line and the table.
        'the block inside a pre nested in a div': event(description(
            '<div>\n<pre>\n' + BLOCK + '</pre>\n</div>\n')),
        # A raw block ends on the first line holding a closing tag, even inside a comment.
        'the block after a pre closed inside a comment': event(description(
            '<pre>\n<!-- </pre> -->\n' + BLOCK + '</pre>\n')),
        'the block after a div whose attribute names pre': event(description(
            '<div data-note="<pre>"></div>\n\n' + BLOCK)),
        'the block after a div holding a commented pre': event(description(
            '<div>\n<!--\n<pre>\n-->\n</div>\n\n' + BLOCK)),
        # A multi-line comment inside the block hides only itself.
        'a multi-line comment inside the block': event(description(BLOCK.replace(
            pipeline + '\n', pipeline + '\n\n<!-- a note\nthat spans lines -->\n'))),
        # A `<!--` that GitHub shows as text opens no comment: in a quoted attribute value, in
        # a code span, escaped, or inline and not closed within its paragraph.
        'the block after a div whose attribute holds <!--': event(description(
            '<div data-note="<!--"></div>\n\n' + BLOCK)),
        'a pipeline line between code spans of <!-- and -->': event(description(BLOCK.replace(
            pipeline + '\n', '`<!--`\n' + pipeline + '\n`-->`\n'))),
        'a pipeline line between an escaped <!-- and -->': event(description(BLOCK.replace(
            pipeline + '\n', '\\<!--\n' + pipeline + '\n-->\n'))),
        'a pipeline line after a paragraph that leaves <!-- open': event(description(
            BLOCK.replace(pipeline + '\n', 'Prefix <!--\n\n' + pipeline + '\n\n-->\n'))),
        # A comment hides only its own text: what comes before and after it shows.
        'a pipeline line after an inline comment closed above it': event(description(
            BLOCK.replace(pipeline + '\n', 'Prefix <!-- a\nnote -->\n' + pipeline + '\n'))),
        # A comment an HTML block leaves open closes at the first `-->` of raw HTML, here an
        # inline comment before the block's content.
        'a block comment closed by an inline comment': event(description(BLOCK.replace(
            begin + '\n', begin + '\n<div>\n<!--\n\nClosed <!-- here -->\n\n'))),
        # A comment opened in a table cell and closed in a later row is text: each row is
        # inline content of its own.
        'a table cell that opens <!-- above a row that has -->': event(description(
            after_row(cells_with(3, '<!-- x') + '\n' + cells_with(3, 'y -->')))),
        # A line indented four columns that continues a paragraph is not code.
        'an indented line continuing the pipeline line': event(description(BLOCK.replace(
            pipeline + '\n', pipeline + '\n    continued\n'))),
        # A fence inside an HTML block is the block's text, and closed inside it hides nothing
        # after the block's blank line.
        'the block after a div holding a closed fence': event(description(
            '<div>\n```\n```\n</div>\n\n' + BLOCK)),
        # A quoted attribute value closed within its HTML block hides nothing after it.
        'the block after a div whose quoted attribute spans lines': event(description(
            '<div data-note="a\nb">\n</div>\n\n' + BLOCK)),
        # A code span hides nothing GitHub renders around it: a bold pipeline prefix before
        # steps in a code span, a Task cell in a code span, a backtick line a blank line ends,
        # and a table under a backtick line, whose header the paragraph above it cannot hold.
        'pipeline steps in a code span': event(description(BLOCK.replace(
            pipeline, steps_in_code))),
        'a Task cell in a code span': event(description(with_row(
            cells_with(1, '`' + round_cells[1] + '`')))),
        'a pipeline line after a blank line ends a backtick line': event(description(
            BLOCK.replace(pipeline + '\n', '`\n\n' + pipeline + '\n`\n'))),
        'the round table between backtick lines closed after its blank line': event(
            description(BLOCK.replace(header + '\n', '`\n' + header + '\n').replace(
                total + '\n\n', total + '\n\n`\n'))),
        'the round table right after a paragraph line': event(description(BLOCK.replace(
            header + '\n', 'The rounds:\n' + header + '\n'))),
        'the round table right after a paragraph and a blank line': event(description(
            BLOCK.replace(header + '\n', 'The rounds:\n\n' + header + '\n'))),
        'a pipeline line after a code span closed above it': event(description(BLOCK.replace(
            pipeline + '\n', 'Ran `af\ntask report`\n' + pipeline + '\n'))),
    }
    for case, payload in passing.items():
        code, said = check(payload)
        assert code == 0, f'{case} failed:\n{said}'
    code, said = check(description(BLOCK), as_body=True)
    assert code == 0, said

    inside_code = 'the af task report block is inside a code block'
    inside_raw = 'the af task report block is inside a raw HTML block'
    hidden = 'part of the af task report block is inside an HTML block'
    # Issue #193: GitHub shows a raw HTML block's lines as literal text, or hides them, however
    # they are indented: its markers are text, and between visible markers its pipeline line
    # and table do not count.
    raw_cases = {}
    for tag in ('pre', 'script', 'style', 'textarea'):
        raw_cases[f'the block inside <{tag}>'] = (event(description(
            f'<{tag}>\n' + BLOCK + f'</{tag}>\n')), inside_raw)
        raw_cases[f'the block indented four spaces inside <{tag}>'] = (event(description(
            f'<{tag}>\n' + four + f'</{tag}>\n')), inside_raw)
        raw_cases[f'visible markers around a body inside <{tag}>'] = (event(description(
            BLOCK.replace(begin + '\n', begin + f'\n<{tag}>\n').replace(
                end + '\n', f'</{tag}>\n' + end + '\n'))), hidden)
    # GitHub escapes a `<script>`, `<style>` or `<textarea>` tag and keeps the `<!--` the
    # block holds: that comment stays open after the raw block's closing tag and hides the
    # pipeline line and the round table (its markdown API, audited for issue #193).
    heading = '### af task report\n\n'
    for tag in ('script', 'style', 'textarea'):
        raw_cases[f'a comment opened in <{tag}> left open past its close'] = (event(description(
            BLOCK.replace(heading, heading + f'<{tag}>\n<!--\n</{tag}>\n'))), hidden)
    failing = {
        'a missing block': (event(description('')), 'no af task report block'),
        'a null body': (event(None), 'no af task report block'),
        'a missing end marker': (event(description(BLOCK.replace(end + '\n', ''))),
                                 'no end marker'),
        'a missing begin marker': (event(description(BLOCK.replace(begin + '\n', ''))),
                                   'no begin marker'),
        'markers out of order': (event(description(end + '\n' + BLOCK.replace(
            begin + '\n', '').replace(end + '\n', '') + begin + '\n')), 'comes before'),
        'a missing pipeline line': (event(description(BLOCK.replace(pipeline + '\n', ''))),
                                    'no pipeline line'),
        'a pipeline line without steps': (event(description(BLOCK.replace(
            pipeline, pipeline.split('**: ')[0] + '**: '))), 'no pipeline line'),
        'a missing column': (event(description(BLOCK.replace(
            header, header.replace(' Findings |', '')))), 'missing the column Findings'),
        'an extra column': (event(description(BLOCK.replace(header, header + ' Cost |'))),
                            'has the extra column Cost: the v1 header has exactly 6'),
        'reordered columns': (event(description(BLOCK.replace(header, header.replace(
            '| Tokens | Active |', '| Active | Tokens |')))),
            'the round table columns are out of order'),
        'a repeated column': (event(description(BLOCK.replace(
            header, header.replace(' Findings |', ' Task |')))),
            'missing the column Findings'),
        'a missing table': (event(description(BLOCK.replace(header + '\n', ''))),
                            'no round table'),
        'an empty table': (event(description(empty_table)), 'has no round row'),
        'two blocks': (event(description(BLOCK + '\n' + BLOCK)), '2 af task report blocks'),
        'a missing totals row': (event(description(BLOCK.replace(total + '\n', ''))),
                                 'has no `Total:` row'),
        'a totals row that is not last': (event(description(BLOCK.replace(
            total + '\n', total + '\n' + rows[0] + '\n'))), 'has no `Total:` row'),
        'the unfilled template': (event(TEMPLATE), 'no round table'),
        'a one-cell placeholder row': (event(description(with_row('| x |'))),
                                       'round row 1 of the round table is a one-cell'),
        'a short row': (event(description(with_row('| ' + ' | '.join(round_cells[:-1]) + ' |'))),
                        'round row 1 of the round table has 5 cells, but the header has 6'),
        'a long row': (event(description(with_row(
            '| ' + ' | '.join(round_cells + ['x']) + ' |'))),
            'has 7 cells, but the header has 6'),
        'an empty Task cell': (event(description(with_row(cells_with(1, '')))),
                               'has an empty Task cell'),
        'empty Round and Outcome cells': (event(description(with_row('| ' + ' | '.join(
            ['', round_cells[1], ''] + round_cells[3:]) + ' |'))),
            'has an empty Round, Outcome cells'),
        # Issue #191: an HTML comment renders as nothing, so it does not fill a cell.
        'a Task cell holding only a comment': (event(description(with_row(
            cells_with(1, '<!--x-->')))), 'round row 1 of the round table has an empty Task'),
        'a Round cell holding only a comment': (event(description(with_row(
            cells_with(0, '<!--x-->')))), 'has an empty Round cell'),
        'an Outcome cell holding only an open comment': (event(description(with_row(
            cells_with(2, '<!-- verified')))), 'has an empty Outcome cell'),
        # Issue #1347: failed gates, non-passing outcomes, and blocking findings must fail CI.
        'final round with gate_failed outcome': (event(description(with_row(
            cells_with(2, 'finished/gate_failed/check_failed')))),
            'final round of the af task report did not pass'),
        'final round with provider_failed outcome': (event(description(with_row(
            cells_with(2, 'finished/provider_failed/provider_network')))),
            'final round of the af task report did not pass'),
        'final round with waiting phase': (event(description(with_row(
            cells_with(2, 'waiting')))),
            'final round of the af task report did not pass'),
        'final round with changes_requested outcome': (event(description(with_row(
            cells_with(2, 'finished/changes_requested/reviewer_findings')))),
            'final round of the af task report did not pass'),
        'final round with gate failed findings cell': (event(description(with_row(
            cells_with(3, 'gate failed')))),
            'reports a failed gate'),
        'Receipt with multi-Task mixed outcome': (event(description(BLOCK.replace(
            '### af task report\n\n',
            '### af task report\n\n#### Receipt\nOutcome: finished/verified, planned\n'
            'Checks: 2 passed, 0 failed, 0 skipped\n\n'))),
            'Receipt reports a non-passing outcome'),
        'Receipt with failed outcome and checks': (event(description(BLOCK.replace(
            '### af task report\n\n',
            '### af task report\n\n#### Receipt\nOutcome: finished/gate_failed/check_failed\n'
            'Checks: 1 passed, 1 failed, 0 skipped\n\n'))),
            'Receipt reports failed checks'),
        'Receipt with unresolved major finding': (event(description(BLOCK.replace(
            '### af task report\n\n',
            '### af task report\n\n#### Receipt\nOutcome: finished/verified\n'
            'Checks: 2 passed, 0 failed, 0 skipped\n'
            'Unresolved findings: 0 blocker, 1 major, 0 minor\n\n'))),
            'Receipt reports unresolved blocking/major findings'),
        'Receipt after round table with failed checks': (event(description(BLOCK.replace(
            '<!-- /af-task-report -->',
            '\n#### Receipt\nOutcome: finished/gate_failed/check_failed\n'
            'Checks: 1 passed, 1 failed, 0 skipped\n'
            'Unresolved findings: 0 blocker, 1 major, 0 minor\n<!-- /af-task-report -->'))),
            'Receipt reports failed checks'),
        'a separator of the wrong width': (event(description(BLOCK.replace(
            separator, separator.replace('| ---: ', '', 1)))),
            'separator row has 5 cells, but the header has 6'),
        'an unescaped pipe in a cell': (event(description(with_row(cells_with(2, 'a|b')))),
                                        'has 7 cells'),
        'a short row without a leading pipe after a valid row': (
            event(description(after_row(unopened_short))),
            'round row 2 of the round table has 5 cells, but the header has 6: `'
            + unopened_short.strip() + '`'),
        'a short row without a trailing pipe after a valid row': (
            event(description(after_row(unclosed_short))),
            'round row 2 of the round table has 5 cells, but the header has 6: `'
            + unclosed_short.strip() + '`'),
        'a one-cell line after a valid row': (event(description(after_row('stray text'))),
                                              'round row 2 of the round table is a one-cell '
                                              'placeholder (`stray text`)'),
        # Issue #191: a block shown as code is not the report.
        'the block in a backtick fence': (event(description('```\n' + BLOCK + '```\n')),
                                          inside_code),
        'the block in a tilde fence with an info string': (event(description(
            '~~~markdown\n' + BLOCK + '~~~\n')), inside_code),
        'the block in a longer fence left open': (event(description('````md\n' + BLOCK)),
                                                  inside_code),
        'the block indented four spaces': (event(description(indented(BLOCK, '    '))),
                                           inside_code),
        'the block indented by a tab': (event(description(indented(BLOCK, '\t'))),
                                        inside_code),
        # A heading, a thematic break, a fence, an HTML block and a list item each end a
        # paragraph: an indented block right after one, with no blank line, is code.
        'the block indented right after an ATX heading': (event(right_after(
            '## af task report\n', four)), inside_code),
        'the block indented right after a setext heading': (event(right_after(
            'af task report\n==============\n', four)), inside_code),
        'the block indented right after a setext heading under a dash line': (event(right_after(
            'af task report\n---\n', four)), inside_code),
        'the block indented right after a thematic break': (event(right_after(
            'Above.\n\n* * *\n', four)), inside_code),
        'the block indented right after a fenced code block': (event(right_after(
            '```sh\naf task report T1\n```\n', four)), inside_code),
        'the block indented right after a one-line HTML block': (event(right_after(
            '<pre>af task report T1</pre>\n', four)), inside_code),
        'the block indented right after a comment that interrupts a paragraph': (event(
            right_after('Paste below.\n<!-- the report -->\n', four)), inside_code),
        'the block indented right after a list item': (event(right_after(
            '- [x] Made through af Tasks.\n', four)), inside_code),
        'the block indented right after an item that interrupts a paragraph': (event(
            right_after('The Tasks:\n1. implement\n', four)), inside_code),
        'an unknown-pipeline line that says something else': (event(description(
            BLOCK.replace(pipeline, '**unknown pipeline**: collected'))), 'no pipeline line'),
        'a Dependabot-like name': (event('', 'dependabot'), 'no af task report block'),
        'a branch that only mentions release': (event('', branch='af/release/notes'),
                                                'no af task report block'),
        # A fork can name its branch anything: only this repository's release/ branch is exempt.
        'a release/ branch from a fork': (event(None, branch='release/0.12.0',
                                                head_repo='someone/afactory'),
                                          'no af task report block'),
        'a release/ branch from a deleted fork': (event(None, branch='release/0.12.0',
                                                        head_repo=None),
                                                  'no af task report block'),
        **raw_cases,
        'the block inside an uppercase PRE with an attribute': (event(description(
            '<PRE class="report">\n' + BLOCK + '</PRE>\n')), inside_raw),
        'the block inside a pre left open': (event(description('<pre>\n' + BLOCK)),
                                             inside_raw),
        'the block inside a pre that interrupts a paragraph': (event(right_after(
            'The report:\n<pre>\n', BLOCK + '</pre>\n')), inside_raw),
        # A fence inside a raw block is its text: it does not end the block.
        'the block after a closed fence inside a pre': (event(description(
            '<pre>\n```\n```\n' + BLOCK + '</pre>\n')), inside_raw),
        'the round table inside a pre': (event(description(BLOCK.replace(
            header + '\n', '<pre>\n' + header + '\n').replace(
                total + '\n\n', total + '\n\n</pre>\n'))), 'no round table'),
        # A comment opened after the begin marker hides everything up to the end marker's
        # `-->`, which closes it.
        'visible markers around a body inside a comment': (event(description(BLOCK.replace(
            begin + '\n', begin + '\n<!--\n'))), hidden),
        'the pipeline line inside a multi-line comment': (event(description(BLOCK.replace(
            pipeline + '\n', '<!--\n' + pipeline + '\n-->\n'))), 'no pipeline line'),
        # A comment opened inside an HTML block stays open after the block ends at its blank
        # line, and Markdown text never closes it, `-->` included: here it runs to the end
        # marker's `-->`.
        'a comment left open in a div after the begin marker': (event(description(
            BLOCK.replace(begin + '\n', begin + '\n<div>\n<!--\n\n'))), hidden),
        'a comment left open in a div past a text -->': (event(description(BLOCK.replace(
            begin + '\n', begin + '\n<div>\n<!--\n\n-->\n\n'))), hidden),
        # An inline comment spans the lines of its paragraph.
        'the pipeline line inside an inline multi-line comment': (event(description(
            BLOCK.replace(pipeline + '\n', 'Prefix <!--\n' + pipeline + '\n-->\n'))),
            'no pipeline line'),
        # Between visible markers, a pipeline line or a round table shown as code does not
        # count: GitHub renders neither.
        'the pipeline line in a fence': (event(description(BLOCK.replace(
            pipeline + '\n', '```\n' + pipeline + '\n```\n'))), 'no pipeline line'),
        'the round table in a fence closed after a blank line': (event(description(
            BLOCK.replace(header + '\n', '```\n' + header + '\n').replace(
                total + '\n\n', total + '\n\n```\n'))), 'no round table'),
        'the pipeline line indented four spaces': (event(description(BLOCK.replace(
            pipeline, '    ' + pipeline))), 'no pipeline line'),
        'the round table indented four spaces': (event(description(BLOCK.replace(
            main_table, indented(main_table, '    ')))), 'no round table'),
        # A fence does not end a `<div>` block, which runs to its blank line: GitHub shows the
        # lines after the fence as the block's literal text.
        'the pipeline line in a div after a closed fence': (event(description(BLOCK.replace(
            pipeline + '\n', '<div>\n```\n```\n' + pipeline + '\n'))), 'no pipeline line'),
        'the round table in a div after a closed fence': (event(description(BLOCK.replace(
            header + '\n', '<div>\n```\n```\n' + header + '\n'))), 'no round table'),
        # A tag an HTML block leaves in a quoted attribute value at its blank line swallows
        # what GitHub renders after it, up to that quote in raw HTML.
        'the block inside an unfinished quoted attribute': (event(description(
            '<div data-note="\n\n' + BLOCK + '\n">\n')), 'no pipeline line'),
        'the pipeline line inside an unfinished quoted attribute': (event(description(
            BLOCK.replace(pipeline + '\n', '<div data-note="\n\n' + pipeline
                          + '\n\n<p>"</p>\n'))), 'no pipeline line'),
        'the round table inside an unfinished quoted attribute': (event(description(
            BLOCK.replace(header + '\n', '<div data-note="\n\n' + header + '\n').replace(
                total + '\n\n', total + '\n\n<p>"</p>\n'))), 'no round table'),
        # A code span may span the lines of a paragraph: GitHub shows a pipeline line between
        # backtick lines as code, its `**` included, as it does a header row whose delimiter
        # row the closing backtick line keeps from it.
        'the pipeline line in a code span across lines': (event(description(BLOCK.replace(
            pipeline + '\n', '`\n' + pipeline + '\n`\n'))), 'no pipeline line'),
        'the pipeline line in a double-backtick code span across lines': (event(description(
            BLOCK.replace(pipeline + '\n', '``\n' + pipeline + '\n``\n'))),
            'no pipeline line'),
        'the pipeline line in a code span opened at the end of a paragraph line': (event(
            description(BLOCK.replace(pipeline + '\n', 'The pipeline: `\n' + pipeline
                                      + '`\n'))), 'no pipeline line'),
        'a pipeline prefix in a code span closed after it': (event(description(BLOCK.replace(
            pipeline + '\n', '`\n' + prefix + '**: ` ' + steps + '\n'))), 'no pipeline line'),
        'the round table header in a code span across lines': (event(description(BLOCK.replace(
            header + '\n', '`\n' + header + '\n`\n'))), 'no round table'),
        # A backtick line right below the totals row is a row of the table, not a code span's
        # end: the table's last row is then no totals row.
        'the round table between backtick lines closed without a blank line': (event(
            description(BLOCK.replace(header + '\n', '`\n' + header + '\n').replace(
                total + '\n', total + '\n`\n'))), 'has no `Total:` row'),
    }
    messages = {}
    for case, (payload, expected) in failing.items():
        code, said = check(payload)
        assert code == 1, f'{case} passed:\n{said}'
        assert expected in said, f'{case}: expected {expected!r} in:\n{said}'
        assert HOW in said, f'{case} does not say how to produce the block:\n{said}'
        messages[case] = said
    # The pipeline line and the round table are each required: hiding one fails on it alone,
    # and says why GitHub does not render it.
    in_code = 'part of the af task report block is inside a code block'
    in_span = 'part of the af task report block is inside a code span'
    alone = {
        'the pipeline line in a fence': ('no round table', in_code),
        'the round table in a fence closed after a blank line': ('no pipeline line', in_code),
        'the pipeline line indented four spaces': ('no round table', in_code),
        'the round table indented four spaces': ('no pipeline line', in_code),
        'the pipeline line in a div after a closed fence': ('no round table', hidden),
        'the round table in a div after a closed fence': ('no pipeline line', hidden),
        'the pipeline line inside an unfinished quoted attribute': ('no round table', hidden),
        'the round table inside an unfinished quoted attribute': ('no pipeline line', hidden),
        'the pipeline line in a code span across lines': ('no round table', in_span),
        'the pipeline line in a double-backtick code span across lines': ('no round table',
                                                                          in_span),
        'the pipeline line in a code span opened at the end of a paragraph line': (
            'no round table', in_span),
        'a pipeline prefix in a code span closed after it': ('no round table', in_span),
    }
    for case, (other, why) in alone.items():
        assert other not in messages[case], f'{case}: {other!r} in:\n{messages[case]}'
        assert why in messages[case], f'{case}: expected {why!r} in:\n{messages[case]}'
    assert hidden in messages['the block inside an unfinished quoted attribute']
    for tag in ('script', 'style', 'textarea'):
        said = messages[f'a comment opened in <{tag}> left open past its close']
        assert 'no pipeline line' in said and 'no round table' in said, said
    distinct = ['a missing block', 'a missing end marker', 'a missing pipeline line',
                'a missing column', 'an extra column', 'reordered columns', 'an empty table',
                'two blocks', 'a missing totals row', 'a one-cell placeholder row',
                'a short row', 'an empty Task cell', 'a separator of the wrong width',
                'the block in a backtick fence', 'the block inside <pre>',
                'visible markers around a body inside <pre>',
                'the pipeline line in a code span across lines']
    assert len({messages[case] for case in distinct}) == len(distinct), \
        'each required part has its own message'

    # Each type 6 name of GFM 0.29 or CommonMark 0.31, opened on the line under an `Intro`
    # paragraph line right above the pipeline line: the checker passes exactly where GitHub
    # renders that pipeline line (TYPE6_AUDIT).
    for tag, rendered in TYPE6_AUDIT.items():
        code, said = check(event(description(BLOCK.replace(
            pipeline + '\n', f'Intro\n<{tag}>\n' + pipeline + '\n'))))
        assert code == (0 if rendered else 1), f'<{tag}>: exit {code}:\n{said}'
        if not rendered:
            assert 'no pipeline line' in said and 'no round table' not in said, \
                f'<{tag}>:\n{said}'
    # The lines added block (ADR-0195): exactly one, rendered as text, holding the title and
    # the table the tool prints; the block is compared with commits only when some are named
    # (see scripts/test-pr-lines.py), so these cases judge the shape.
    def lines_block(*body):
        return '<!-- af-pr-lines:v1 -->\n' + '\n'.join(body) + '\n<!-- /af-pr-lines -->\n'

    header = ['| Area | Changes | + | − | Share of additions |', '|:--|--:|:--|:--|:--|']
    table = lines_block('**Lines added: 18.9k**', '', *header, '| **crates** | **+12k/−0** | **████████████** |  | **64%** |',
                        '| **docs** | **+5.5k/−0** | **█████▌** |  | **29%** |', '| **tests** | **+1.3k/−0** | **█▎** |  | **7%** |')
    lines_passing = {
        'a lines block with a table': event(description(BLOCK, table)),
        'a lines block with a dot directory and a tenth': event(description(BLOCK, lines_block(
            '**Lines added: 10k**', '', *header, '| **x** | **+9.9k/−0** | **████████████** |  | **96%** |',
            '| **.github** | **+412/−0** | **▌** |  | **4%** |'))),
        'a lines block with a root file and a sliver': event(description(BLOCK, lines_block(
            '**Lines added: 7.5k**', '', *header, '| **crates** | **+7.5k/−0** | **████████████** |  | **100%** |',
            '| **Cargo.lock** | **+4/−0** | **▏** |  | **<1%** |'))),
        'the lines block before the report block': event(LINES + '\n' + description(BLOCK, '')),
        'a comment after the title': event(description(BLOCK, lines_block(
            '**Lines added: none** <!-- counted 2026-10-22 -->'))),
        'the table without a blank line after the title': event(description(BLOCK, lines_block(
            '**Lines added: 12**', *header, '| **docs** | **+12/−0** | **████████████** |  | **100%** |'))),
        'the lines block with CRLF line endings': event(description(BLOCK).replace('\n', '\r\n')),
    }
    for case, payload in lines_passing.items():
        code, said = check(payload)
        assert code == 0, f'{case} failed:\n{said}'
        assert 'the figures were not compared' in said, f'{case}:\n{said}'
    lines_failing = {
        'no lines block': (event(description(BLOCK, '')), 'no lines added block'),
        'two lines blocks': (event(description(BLOCK, LINES + LINES)), '2 lines added blocks'),
        'an empty lines block': (event(description(BLOCK, lines_block(''))), 'is empty'),
        "the unfilled template's lines block": (event(TEMPLATE), 'is empty'),
        'the one-line shape of the first draft': (event(description(BLOCK, lines_block(
            'Lines added: docs/3 tests/4'))), 'the first line is not the title'),
        'a title with an exact figure past 1000': (event(description(BLOCK, lines_block(
            '**Lines added: 5000**'))), 'the first line is not the title'),
        'a title without its table': (event(description(BLOCK, lines_block(
            '**Lines added: 5k**'))), 'the title is not followed by the table'),
        'none followed by a table': (event(description(BLOCK, lines_block(
            '**Lines added: none**', '', *header, '| **docs** | **+3/−0** | **████████████** |  | **100%** |'))),
            'is the whole block, but more follows'),
        'a table with another header': (event(description(BLOCK, lines_block(
            '**Lines added: 3**', '', '| Dir | Lines | Share |', '|:--|--:|:--|',
            '| **docs** | **+3/−0** | **████████████** |  | **100%** |'))), 'is not the table header'),
        'a row without its share': (event(description(BLOCK, lines_block(
            '**Lines added: 3**', '', *header, '| docs | 3 |'))), 'not a row of five cells'),
        'a row with an exact figure past 1000': (event(description(BLOCK, lines_block(
            '**Lines added: 5k**', '', *header, '| **docs** | **+5000/−0** | **████████████** |  | **100%** |'))),
            'invalid changes or share'),
        'two rows for one directory': (event(description(BLOCK, lines_block(
            '**Lines added: 6**', '', *header, '| **docs** | **+3/−0** | **████████████** |  | **50%** |',
            '| **docs** | **+3/−0** | **████████████** |  | **50%** |'))), '`docs` has two rows'),
        'a lines block in a backtick fence': (event(description(BLOCK, '```\n' + LINES
                                                                + '```\n')), 'inside a code block'),
        'a lines block indented four spaces': (event(description(BLOCK, ''.join(
            '    ' + line for line in LINES.splitlines(keepends=True)))), 'inside a code block'),
        'a lines block inside <pre>': (event(description(BLOCK, '<pre>\n' + LINES + '</pre>\n')),
                                       'inside a raw HTML block'),
        'the title inside a comment': (event(description(BLOCK, lines_block(
            '<!-- **Lines added: none** -->'))), 'inside a code block, an HTML block or an HTML comment'),
        # A line that opens with a comment is an HTML block to GitHub, whatever follows the
        # comment on it (CommonMark 4.6, type 2).
        'the title after a comment that opens its line': (event(description(BLOCK, lines_block(
            '<!-- counted --> **Lines added: none**'))), 'inside a code block, an HTML block or an HTML comment'),
        'the table in a fence after the title': (event(description(BLOCK, lines_block(
            '**Lines added: 12**', '', '```', *header, '| **docs** | **+12/−0** | **████████████** |  | **100%** |', '```'))),
            'part of the lines added block is inside a code block'),
        'a fenced row after a whole table': (event(description(BLOCK, lines_block(
            '**Lines added: 12**', '', *header, '| **docs** | **+12/−0** | **████████████** |  | **100%** |', '```',
            '| **x** | **+1/−0** | **████████████** |  | **1%** |', '```'))), 'part of the lines added block is inside a code block'),
        'a comment line inside the block': (event(description(BLOCK, lines_block(
            '**Lines added: none**', '<!-- counted 2026-10-22 -->'))),
            'part of the lines added block is inside a code block, an HTML block or an HTML comment'),
        'a lines block with its end marker first': (event(description(BLOCK,
            '<!-- /af-pr-lines -->\n**Lines added: none**\n<!-- af-pr-lines:v1 -->\n')),
            'comes before the begin marker'),
        'a lines block without its end marker': (event(description(BLOCK,
            '<!-- af-pr-lines:v1 -->\n**Lines added: none**\n')), 'has no end marker'),
    }
    for case, (payload, expected) in lines_failing.items():
        code, said = check(payload)
        assert code == 1, f'{case} passed:\n{said}'
        assert expected in said, f'{case}: expected {expected!r} in:\n{said}'
        assert 'scripts/pr-lines.py' in said, f'{case} does not say how to produce the block:\n{said}'
        if case != "the unfilled template's lines block":
            assert 'af task report: the description carries one well-formed block' in said, \
                f'{case}: the report block is judged on its own:\n{said}'
    # Both checks run: a description failing both says both.
    code, said = check(event(description(BLOCK.replace(pipeline + '\n', ''), '')))
    assert code == 1 and 'no pipeline line' in said and 'no lines added block' in said, said
    assert HOW in said and 'scripts/pr-lines.py' in said, said
    # --no-diff keeps the shape check and says the figures were not compared.
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'body.md'
        path.write_text(description(BLOCK, table), encoding='utf-8')
        result = subprocess.run([sys.executable, '-I', str(SCRIPT), '--body', str(path),
                                 '--no-diff'], capture_output=True, text=True, env={})
        assert result.returncode == 0, result.stdout + result.stderr
        assert 'the figures were not compared' in result.stdout, result.stdout
    workflow_cases = workflow_contract()
    refreshes = refreshing(pipeline)
    local_preflight()
    quarantine_cases = quarantine()
    section_cases = sections()
    afl_cases = verified_afl()
    post_e_cases = post_e_enforcement(table)
    print(f'check-pr-report: {len(passing) + 1} passing and {len(failing)} failing cases, '
          f'{len(TYPE6_AUDIT)} type 6 names; lines added: {len(lines_passing)} passing and '
          f'{len(lines_failing)} failing cases; {refreshes} refresh cases; test quarantine: '
          f'{quarantine_cases} cases; What and Why: {section_cases} cases; '
          f'verified AFL: {afl_cases} checker cases and {workflow_cases} workflow cases; '
          f'post-E: {post_e_cases} cases')


def post_e_enforcement(table):
    """ADR-0271 opt-in --enforce-post-e rules: reject bare v1 and unwaived native reports."""
    with tempfile.TemporaryDirectory() as tmp:
        def run_case(body, *, afl_verified=False, enforce_post_e=True):
            path = Path(tmp) / 'body.md'
            path.write_text(body, encoding='utf-8')
            cmd = [sys.executable, '-I', str(SCRIPT), '--body', str(path), '--no-diff']
            if afl_verified:
                cmd.append('--afl-verified')
            if enforce_post_e:
                cmd.append('--enforce-post-e')
            return subprocess.run(cmd, capture_output=True, text=True, env={})

        # 1. Bare legacy v1 fails closed under --enforce-post-e.
        v1 = description('<!-- afl-run-report@1 legacy -->\n', table)
        r = run_case(v1, afl_verified=True)
        assert r.returncode == 1 and 'E_LEGACY_REPORT_VERSION_INSUFFICIENT_POST_E' in r.stderr, r.stderr

        # 2. Verified v2 passes cleanly under --enforce-post-e.
        v2 = description('<!-- afl-run-report@2 signedv2 -->\n', table)
        r = run_case(v2, afl_verified=True)
        assert r.returncode == 0, r.stdout + r.stderr

        # 3. Unwaived native af-task-report:v1 fails closed under --enforce-post-e, passes pre-E.
        native = description(BLOCK, table)
        r = run_case(native, enforce_post_e=True)
        assert r.returncode == 1 and 'E_UNWAIVED_NATIVE_REPORT_FORBIDDEN' in r.stderr, r.stderr
        r_pre = run_case(native, enforce_post_e=False)
        assert r_pre.returncode == 0, r_pre.stdout + r_pre.stderr

        # 4. Waived native af-task-report:v1 with af-gap-waiver:v1 passes under --enforce-post-e.
        waived = description(BLOCK + '\n<!-- af-gap-waiver:v1 -->\n', table)
        r = run_case(waived, enforce_post_e=True)
        assert r.returncode == 0, r.stdout + r.stderr
    return 5


GIT_ENV = {
    **os.environ, 'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1',
    'GIT_AUTHOR_NAME': 'Fixture', 'GIT_AUTHOR_EMAIL': 'fixture@example.invalid',
    'GIT_COMMITTER_NAME': 'Fixture', 'GIT_COMMITTER_EMAIL': 'fixture@example.invalid',
}
QBEGIN, QEND = '<!-- af-pr-quarantine:v1 -->', '<!-- /af-pr-quarantine -->'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def git(repo, *args):
    return subprocess.run(['git', '-C', str(repo), *args], check=True, capture_output=True,
                          text=True, env=GIT_ENV).stdout.strip()


def entry(evidence, issue=None, state='quarantined', expires='2026-11-12'):
    found = {'state': state, 'since': '2026-10-29', 'expires': expires, 'evidence': evidence}
    return found if issue is None else {**found, 'issue': issue}


def commit(repo, tests, message):
    """Commit `tests` as the quarantine file (None: no file; a str: those bytes)."""
    path = repo / '.config' / 'test-quarantine.json'
    if tests is None:
        path.unlink(missing_ok=True)
    else:
        path.parent.mkdir(exist_ok=True)
        path.write_text(tests if isinstance(tests, str) else json.dumps(
            {'schema': 'af.test-quarantine/1', 'tests': tests}, indent=2), encoding='utf-8')
    git(repo, 'add', '-A')
    git(repo, 'commit', '-qm', message, '--allow-empty')
    return git(repo, 'rev-parse', 'HEAD')


def local_preflight():
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        git(repo, 'init', '-q')
        base = commit(repo, None, 'base')
        git(repo, 'update-ref', 'refs/remotes/origin/main', base)
        head = commit(repo, {'af::it example::flaky': entry(['T1', 'T2'])}, 'head')
        (repo / 'scripts').symlink_to(ROOT / 'scripts', target_is_directory=True)
        quarantine = load('pr_quarantine', QUARANTINE)
        block = quarantine.block(quarantine.render(base, head, repo))
        name = '-body $(shell touch EXPANDED); $HOME "quotes" #.md'
        source = repo / name

        def run(body, expected=None, extra=()):
            supplied = body.replace('\n', '\r\n').encode()
            source.write_bytes(supplied)
            result = subprocess.run(
                ['make', '-s', '-f', ROOT / 'Makefile', 'pr-preflight', f'BODY={name}', *extra],
                cwd=repo, env={**GIT_ENV, 'TMPDIR': tmp}, capture_output=True, text=True)
            assert source.read_bytes() == supplied and not (repo / 'EXPANDED').exists()
            copies = list(repo.glob('af-pr-preflight-*/body.md'))
            if expected is not None:
                assert result.returncode and expected in result.stderr and not copies, result
                return None
            assert result.returncode == 0 and len(copies) == 1, result
            assert f'validated copy at {copies[0]}' in result.stdout, result
            assert 'the figures match' in result.stdout and 'it matches' in result.stdout, result
            prepared = copies[0].read_bytes()
            copies[0].unlink()
            copies[0].parent.rmdir()
            return prepared

        valid = description(BLOCK) + '\n' + block
        prepared = run(valid)
        assert b'**Lines added: none**' not in prepared and b'\r\n' in prepared
        inserted = run(valid.replace(LINES, ''))
        assert b'<!-- af-pr-lines:v1 -->' in inserted
        assert run(prepared.decode().replace('\r\n', '\n'),
                   extra=(f'BASE={base}', f'HEAD={head}')) == prepared
        run(valid.replace('Paginate the listing.', ''), 'What')
        run(valid.replace('Large listings time out.', ''), 'Why')
        run(valid.replace(BLOCK, ''), 'af task report:')
        run(valid.replace(BLOCK, '<!-- af-task-report:v1 -->\n'), 'af task report:')
        run(valid.replace('<!-- /af-pr-lines -->', ''), 'lines added:')
        run(valid.replace(block, ''), 'test quarantine:')
        run(valid.replace('flaky in 2', 'flaky in 3'), 'test quarantine:')
        run(valid, 'BASE must resolve to a local commit', extra=('BASE=bad-ref',))


def quarantine():
    """The quarantine block: the renderer on its own, and the check given the commits; returns
    the number of cases."""
    tool = load('pr_quarantine', QUARANTINE)
    lines = load('pr_lines', ROOT / 'scripts' / 'pr-lines.py')
    cases = 0
    old = 'af::it old::kept'
    one = 'af::it capture::a_settled_worktree_is_admitted_on_retry'
    two = 'af::it alpha::case'
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp) / 'repo'
        repo.mkdir()
        git(repo, 'init', '-q', '-b', 'main')
        fork = commit(repo, {old: entry(['T0', 'T9'])}, 'base')
        branches = {
            'one': {old: entry(['T0', 'T9']), one: entry(['T1', 'T2'], 466)},
            'two': {old: entry(['T0', 'T9']), one: entry(['T1', 'T2'], 466),
                    two: entry(['T3'], state='flaky')},
            'change': {old: entry(['T0', 'T9', 'T5'], 12, expires='2026-11-10')},
            'remove': {},
            'malformed': '{"schema": "af.test-quarantine/1", "tests": [',
            'bad-entry': {old: entry(['T0', 'T9']), one: {'state': 'gone'}},
            'no-since': {one: {'state': 'quarantined', 'expires': '2026-11-12', 'evidence': ['T1']}},
            'bad-date': {one: entry(['T1'], expires='soon')},
            'long-window': {one: entry(['T1'], expires='2026-11-30')},
            'bad-identity': {'not-an-identity': entry(['T1'])},
            'bad-evidence': {one: entry(['T 1'])},
            'unknown-field': {one: {**entry(['T1']), 'owner': 'me'}},
        }
        heads = {}
        for name, tests in branches.items():
            git(repo, 'checkout', '-q', '-b', name, fork)
            heads[name] = commit(repo, tests, name)
        # Main moves on after the fork and quarantines `one` too: the fork point, not main's
        # tip, is what the head is compared with, so `one` still counts as added.
        git(repo, 'checkout', '-q', 'main')
        commit(repo, {old: entry(['T0', 'T9']), one: entry(['T1', 'T2'], 466)}, 'later on main')
        # A repository whose fork point has no quarantine file at all.
        git(repo, 'checkout', '-q', '--orphan', 'bare')
        git(repo, 'rm', '-rqf', '.')
        bare = commit(repo, None, 'no file')
        git(repo, 'checkout', '-q', '-b', 'absent', bare)
        heads['absent'] = commit(repo, {one: entry(['T1', 'T2'], 466)}, 'first entry')

        def render(base, head):
            done = subprocess.run([sys.executable, '-I', str(QUARANTINE), '--repo', str(repo),
                                   '--base', base, '--head', head], capture_output=True,
                                  text=True, env=GIT_ENV)
            return done.returncode, done.stdout, done.stderr

        row_one = (f"| `{one}` | quarantined | 2026-11-12 | quarantined; flaky in 2 Tasks' "
                   'gates: T1, T2; #466 |')
        row_two = ("| `af::it alpha::case` | flaky | 2026-11-12 | flaky; flaky in 1 Task's "
                   'gates: T3 |')
        table = ['', '| Test | State | Expires | Why |', '|---|---|---|---|']
        expected = {
            'one': '\n'.join([QBEGIN, '**Quarantined tests added: 1**', *table, row_one, QEND, '']),
            'two': '\n'.join([QBEGIN, '**Quarantined tests added: 2**', *table, row_two, row_one,
                              QEND, '']),
            'absent': '\n'.join([QBEGIN, '**Quarantined tests added: 1**', *table, row_one, QEND,
                                 '']),
        }
        base = {'absent': 'bare'}
        for name, block in expected.items():
            code, out, err = render(base.get(name, 'main'), name)
            assert (code, out, err) == (0, block, ''), (name, code, out, err)
            cases += 1
        for name in ('change', 'remove'):
            code, out, err = render('main', name)
            assert (code, out) == (0, ''), (name, code, out, err)
            assert err == 'no quarantined tests added: no block needed\n', (name, err)
            cases += 1
        for name, why in (('malformed', 'is not JSON'), ('bad-entry', 'is malformed'),
                          ('no-since', "missing field ['since']"),
                          ('bad-date', 'not both YYYY-MM-DD dates'),
                          ('long-window', 'at most 14 days after it'),
                          ('bad-identity', 'not a `<binary_id> <test name>` nextest identity'),
                          ('bad-evidence', 'not a non-empty list of af Task IDs'),
                          ('unknown-field', "unknown field ['owner']")):
            code, out, err = render('main', name)
            assert code == 1 and out == '', (name, code, out, err)
            assert f'.config/test-quarantine.json at {name}' in err and why in err, (name, err)
            cases += 1
        # A malformed file at the fork point is named as the fork point.
        git(repo, 'checkout', '-q', '-b', 'bad-fork', fork)
        bad_fork = commit(repo, {old: entry(['T0'], expires='soon')}, 'bad fork')
        git(repo, 'checkout', '-q', '-b', 'on-bad-fork', bad_fork)
        commit(repo, {old: entry(['T0'], expires='soon'), one: entry(['T1', 'T2'])}, 'on it')
        code, out, err = render('bad-fork', 'on-bad-fork')
        assert code == 1 and out == '' and f'at the fork point {bad_fork}' in err \
            and 'is malformed' in err, (code, out, err)
        cases += 1
        # A `|` in a cell is escaped and read back; a valid entry never holds one.
        assert tool.escape('a|b') == 'a\\|b' and tool.row_cells('| `a\\|b` | x |') == ['`a|b`', 'x']
        cases += 1
        for ref, why in (('no-such-ref', 'no-such-ref'), ('bare', 'no common ancestor')):
            code, out, err = render(ref, 'two')
            assert code == 1 and out == '' and why in err, err
            cases += 1
        # The parser reads a rendered block back, its rows in order, and refuses a block whose
        # title, rows or reasons disagree.
        body = tool.render('main', 'two', repo)
        rows = body.splitlines()
        parsed = tool.parse(rows)[0]
        assert parsed['count'] == 2 and {row[0] for row in parsed['rows']} == {one, two}, parsed
        assert tool.parse(rows[:4] + rows[4:][::-1])[0] != parsed
        for bad, why in [
                (rows[:-1], 'the title says 2 quarantined tests added, but the table has 1 rows'),
                (rows[:4] + [rows[4], rows[4]], 'has two rows'),
                (rows[:4] + [rows[4].replace('flaky;', 'quarantined;')], 'not a row'),
                (rows[:4] + [rows[5].replace('2 Tasks', '3 Tasks')], 'not a row'),
                (rows[:4] + [rows[5].replace('2026-11-12', 'soon')], 'not a row'),
                (['**Quarantined tests added: 0**'], 'the first line is not the title')]:
            assert tool.parse(bad) == (None, tool.parse(bad)[1]) and why in tool.parse(bad)[1], \
                (bad, tool.parse(bad))
            cases += 1

        def described(branch, quarantine_block=''):
            lines_block = lines.block(lines.report(lines.numstat(repo, base.get(branch, 'main'),
                                                                 branch)))
            return (description(BLOCK, lines_block) + ('\n## Test quarantine\n\n' + quarantine_block
                                                      if quarantine_block else ''))

        def checked(text, *args):
            with tempfile.TemporaryDirectory() as scratch:
                path = Path(scratch) / 'body.md'
                path.write_text(text, encoding='utf-8')
                done = subprocess.run([sys.executable, '-I', str(SCRIPT), '--body', str(path),
                                       '--repo', str(repo), *args], capture_output=True,
                                      text=True, env=GIT_ENV)
                return done.returncode, done.stdout + done.stderr

        paste = 'paste this block, both markers included'
        differing = expected['two'].replace('2026-11-12 | quarantined', '2026-11-13 | quarantined')
        reordered = expected['two'].replace(row_two + '\n' + row_one, row_one + '\n' + row_two)
        fenced = '```markdown\n' + expected['two'] + '```\n'
        # Each marker sits in a comment left open on the line above it, as a template's
        # guidance might quote them: GitHub hides both.
        commented = ('<!-- The block starts with\n' + QBEGIN + '\n<!-- and ends with\n' + QEND
                     + '\n')
        for name, (branch, block, args, code, said) in {
                'the exact block': ('two', expected['two'], (), 0, 'it matches the pull request'),
                'the exact block, rows reordered': ('two', reordered, (), 1,
                                                    'is not that of this pull request'),
                'a block from a fork point with no file': ('absent', expected['absent'], (), 0,
                                                           'it matches'),
                'a missing block': ('two', '', (), 1, 'no quarantine block'),
                'a differing block': ('two', differing, (), 1, 'is not that of this pull request'),
                'a block for the tests main added since the fork': (
                    'one', expected['one'], (), 0, 'it matches'),
                'a stale block when a change adds none': (
                    'change', expected['one'], (), 1,
                    'no quarantined tests are added: remove the af-pr-quarantine block'),
                'a stale block when a removal adds none': (
                    'remove', expected['one'], (), 1, 'remove the af-pr-quarantine block'),
                'no block when none is added': ('change', '', (), 0, 'add no quarantined test'),
                'a fenced block when none is added': ('remove', fenced, (), 0,
                                                     'add no quarantined test'),
                'a fenced block when one is required': ('two', fenced, (), 1,
                                                        'inside a code block'),
                'commented markers when none is added': ('change', commented, (), 0,
                                                         'add no quarantined test'),
                'commented markers when one is required': ('two', commented, (), 1,
                                                           'inside an HTML comment'),
                'an unreadable file at the head': ('malformed', '', (), 1,
                                                   'could not read the quarantined tests added'),
                # Without the commits only a block present is checked, for its shape.
                'shape only: a well-formed block': ('two', expected['one'], ('--no-diff',), 0,
                                                    'one well-formed block; it was not compared'),
                'shape only: no block': ('two', '', ('--no-diff',), 0,
                                         'carries no block; it was not compared'),
                'shape only: a malformed block': (
                    'two', expected['one'].replace(' | quarantined |', ' | gone |'),
                    ('--no-diff',), 1, 'is not what `scripts/pr-quarantine.py` prints'),
                'shape only: an empty block': ('two', QBEGIN + '\n' + QEND + '\n', ('--no-diff',), 1,
                                               'the quarantine block is empty'),
        }.items():
            diff = () if args else ('--diff', base.get(branch, 'main'), heads[branch])
            exit_code, out = checked(described(branch, block), *diff, *args)
            assert exit_code == code, f'{name}: exit {exit_code}:\n{out}'
            assert said in out, f'{name}: expected {said!r} in:\n{out}'
            if code:
                assert 'scripts/pr-quarantine.py' in out, f'{name}: no how:\n{out}'
                assert 'af task report: the description carries one well-formed block' in out \
                    and 'lines added: the description carries one well-formed block' in out, \
                    f'{name}: the other blocks are judged on their own:\n{out}'
            if code and branch == 'two' and not args and 'unreadable' not in name:
                assert paste in out and expected['two'] in out, f'{name}: no block to paste:\n{out}'
            cases += 1
        # The event names the commits; an exempt pull request needs no block at all.
        for author, block, code in (('contributor', expected['two'], 0), ('contributor', '', 1),
                                    ('dependabot[bot]', '', 0)):
            payload = event(described('two', block), author)
            payload['pull_request']['base']['sha'] = fork
            payload['pull_request']['head']['sha'] = heads['two']
            with tempfile.TemporaryDirectory() as scratch:
                path = Path(scratch) / 'event.json'
                path.write_text(json.dumps(payload), encoding='utf-8')
                done = subprocess.run([sys.executable, '-I', str(SCRIPT), '--event', str(path),
                                       '--repo', str(repo)], capture_output=True, text=True,
                                      env=GIT_ENV)
            assert done.returncode == code, (author, block, done.stdout + done.stderr)
            cases += 1
    return cases


# What `scripts/pr-lines.py` renders for the fixture repository's commits: twelve lines of docs.
RENDERED = ('**Lines added: 12**\n\n| Area | Changes | + | − | Share of additions |\n|:--|--:|:--|:--|:--|\n'
            '| **docs** | **+12/−0** | **████████████** |  | **100%** |')
FRESH = '<!-- af-pr-lines:v1 -->\n' + RENDERED + '\n<!-- /af-pr-lines -->\n'
STALE = FRESH.replace('| docs/ | 12 |', '| docs/ | 11 |').replace('**Lines added: 12**',
                                                              '**Lines added: 11**')


def refreshing(pipeline):
    """`--refresh-into` (ADR-0270): the pure replacement, then the real entry on a repository
    whose commits add twelve lines of docs. Returns the number of cases."""
    spec = importlib.util.spec_from_file_location('check_pr_report', SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    refresh = module.refresh
    end = '<!-- /af-task-report -->\n'
    absent = description(BLOCK, '')
    fenced = description(BLOCK, '```\n' + STALE + '```\n')
    cases = {
        # A stale block is replaced in place, its markers and everything around it kept.
        'a stale block': (description(BLOCK, STALE), description(BLOCK, FRESH)),
        'the template\'s empty block': (description(BLOCK, '<!-- af-pr-lines:v1 -->\n'
                                                           '<!-- /af-pr-lines -->\n'),
                                        description(BLOCK, FRESH)),
        'a stale block with indented markers and a note around it': (
            'Note.\n' + description(BLOCK, '  <!-- af-pr-lines:v1 -->\n**Lines added: 3**\n'
                                    '  <!-- /af-pr-lines -->\n'),
            'Note.\n' + description(BLOCK, '  <!-- af-pr-lines:v1 -->\n' + RENDERED
                                    + '\n  <!-- /af-pr-lines -->\n')),
        # Without markers, after a blank line right after the report block's end marker.
        'an absent block': (absent, absent.replace(end, end + '\n' + FRESH)),
        'an absent block, the report block last': (
            'Intro.\n\n' + BLOCK, 'Intro.\n\n' + BLOCK + '\n' + FRESH),
        'an absent block, the report block last without a newline': (
            'Intro.\n\n' + BLOCK.rstrip('\n'), 'Intro.\n\n' + BLOCK + '\n' + FRESH),
        'an absent block, text right after the report block': (
            'Intro.\n\n' + BLOCK + 'After.\n', 'Intro.\n\n' + BLOCK + '\n' + FRESH + '\nAfter.\n'),
        # At the end of a description without a report block.
        'no report block': ('## What\n\nX.', '## What\n\nX.\n\n' + FRESH),
        'no report block, ending in a blank line': ('X.\n\n', 'X.\n\n' + FRESH),
        'an empty description': ('', FRESH),
        # Markers shown as code are text: they stay, and the real block is inserted.
        'markers inside a code fence': (fenced, fenced.replace(end, end + '\n' + FRESH)),
    }
    # Empty bold wrappers must not normalize to canonical blank zero bars.
    tool = module.pr_lines()
    for added, deleted, column in [(0, 2, 2), (2, 0, 3)]:
        rendered = tool.render_entries([(added, deleted, 'crates/a/src/lib.rs')])
        canonical = description(BLOCK, tool.BEGIN + '\n' + rendered + '\n' + tool.END + '\n')
        assert module.lines_problems(canonical, rendered) == []
        for index in [4, 5]:
            for bad in ['**', '***', '****']:
                rows = rendered.splitlines()
                cells = tool.row_cells(rows[index])
                assert cells[column] == ''
                cells[column] = bad
                rows[index] = '| ' + ' | '.join(cells) + ' |'
                malformed = '\n'.join(rows)
                before = canonical.replace(rendered, malformed)
                assert before != canonical, (column, index, bad)
                assert module.lines_problems(before, rendered), (column, index, bad)
                repaired = refresh(before, rendered)
                assert repaired == canonical, (column, index, bad, repaired)
                assert module.lines_problems(repaired, rendered) == []
    for case, (before, after) in cases.items():
        assert refresh(before, RENDERED) == after, f'{case}:\n{refresh(before, RENDERED)!r}'
        if not before:
            continue  # no line ending to follow: `\n`
        crlf = refresh(before.replace('\n', '\r\n'), RENDERED)
        assert crlf == after.replace('\n', '\r\n'), f'{case} with CRLF:\n{crlf!r}'
    # Everything else of the description stays byte for byte, line endings included.
    mixed = description(BLOCK, STALE).replace('## What\n', '## What\r\n')
    assert refresh(mixed, RENDERED) == description(BLOCK, FRESH).replace('## What\n',
                                                                         '## What\r\n')
    # No one place for the block: nothing is refreshed.
    nowhere = {
        'two blocks': description(BLOCK, STALE + STALE),
        'a begin marker alone': description(BLOCK, '<!-- af-pr-lines:v1 -->\n'),
        'an end marker alone': description(BLOCK, '<!-- /af-pr-lines -->\n'),
        'markers out of order': description(BLOCK, '<!-- /af-pr-lines -->\n'
                                                   '<!-- af-pr-lines:v1 -->\n'),
    }
    for case, before in nowhere.items():
        assert refresh(before, RENDERED) is None, case
    runs = []

    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        repo = tmp / 'repo'
        repo.mkdir()

        def git(*args):
            return subprocess.run(['git', '-C', str(repo), *args], check=True,
                                  capture_output=True, text=True, env=GIT_ENV).stdout.strip()

        git('init', '-q', '-b', 'main')
        (repo / 'README.md').write_text('one\n', encoding='utf-8')
        git('add', '-A')
        git('commit', '-qm', 'base')
        base = git('rev-parse', 'HEAD')
        (repo / 'docs').mkdir()
        (repo / 'docs' / 'a.md').write_text(''.join(f'{n}\n' for n in range(12)),
                                            encoding='utf-8')
        git('add', '-A')
        git('commit', '-qm', 'head')
        head = git('rev-parse', 'HEAD')
        into = tmp / 'refreshed.md'

        def run(body, *args, event_payload=None):
            """Run the script in refresh mode; return (exit code, output, what it wrote)."""
            into.unlink(missing_ok=True)
            runs.append(body)
            source = tmp / ('event.json' if event_payload else 'body.md')
            if event_payload:
                source.write_text(json.dumps(event_payload), encoding='utf-8')
                flags = ['--event', str(source)]
            else:
                source.write_bytes(body.encode('utf-8'))
                flags = ['--body', str(source), '--diff', base, head]
            done = subprocess.run([sys.executable, '-I', str(SCRIPT), *flags, '--repo', str(repo),
                                   '--refresh-into', str(into), *args], capture_output=True,
                                  text=True, env=GIT_ENV)
            wrote = into.read_bytes().decode('utf-8') if into.exists() else None
            return done.returncode, done.stdout + done.stderr, wrote

        # Stale: the description is written with the block replaced, and the check passes.
        code, said, wrote = run(description(BLOCK, STALE))
        assert code == 0 and wrote == description(BLOCK, FRESH), said
        assert 'the block is not that of this pull request\'s commits; wrote the description' \
            in said, said
        for bad in ['**', '***', '****']:
            malformed = FRESH.replace(' |  | ', ' | ' + bad + ' | ', 1)
            assert malformed != FRESH
            code, said, wrote = run(description(BLOCK, malformed))
            assert code == 0 and wrote == description(BLOCK, FRESH), (bad, said, wrote)
        # Absent: inserted after the report block.
        code, said, wrote = run(absent)
        assert code == 0 and wrote == absent.replace(end, end + '\n' + FRESH), said
        assert 'the description has no block; wrote the description' in said, said
        # CRLF, read and written as it is.
        code, said, wrote = run(description(BLOCK, STALE).replace('\n', '\r\n'))
        assert code == 0 and wrote == description(BLOCK, FRESH).replace('\n', '\r\n'), said
        # Matching: nothing is written, and the check passes as it does without the flag.
        code, said, wrote = run(description(BLOCK, FRESH))
        assert code == 0 and wrote is None, said
        assert 'the figures match the pull request\'s commits' in said, said
        # A malformed Task report block fails with today's message, and nothing is written.
        code, said, wrote = run(description(BLOCK.replace(pipeline + '\n', ''), STALE))
        assert code == 1 and wrote is None, said
        assert 'no pipeline line' in said and HOW in said, said
        code, said, wrote = run(description('', ''))
        assert code == 1 and wrote is None and 'no af task report block' in said, said
        # Verified AFL descriptions preserve the signed prefix and refresh through either input.
        signed = '<!-- afl-run-report@1 fixture -->\n'
        afl_body = signed + '\n' + INTRO
        payload = event(afl_body)
        payload['pull_request']['base']['sha'] = base
        payload['pull_request']['head']['sha'] = head
        code, said, wrote = run(None, '--afl-verified', event_payload=payload)
        assert code == 0 and wrote == afl_body + FRESH, (said, wrote)
        code, said, wrote = run(afl_body + STALE, '--afl-verified')
        assert code == 0 and wrote == afl_body + FRESH, (said, wrote)
        code, said, wrote = run(afl_body + STALE + '<!-- af-task-report:v1 -->\n', '--afl-verified')
        assert code == 1 and wrote is None and 'no end marker' in said, said
        # A missing explanation cannot be repaired by refreshing the lines block.
        code, said, wrote = run(description(BLOCK, STALE).replace(
            'Large listings time out.', '<!-- Explain why. -->'))
        assert code == 1 and wrote is None and 'add visible prose under `## Why`' in said, said
        # Two lines blocks: refused as without the flag, with the block to paste.
        code, said, wrote = run(description(BLOCK, STALE + STALE))
        assert code == 1 and wrote is None, said
        assert '2 lines added blocks' in said and 'the description was not refreshed' in said, said
        assert 'to paste:\n' + FRESH.rstrip('\n') in said, said
        # Without the flag, an absent block is refused with the block to paste, as the
        # workflow's fallback prints it when the write is refused.
        source = tmp / 'body.md'
        source.write_text(absent, encoding='utf-8')
        done = subprocess.run([sys.executable, '-I', str(SCRIPT), '--body', str(source), '--diff',
                               base, head, '--repo', str(repo)], capture_output=True, text=True,
                              env=GIT_ENV)
        runs.append(absent)
        assert done.returncode == 1 and 'no lines added block' in done.stderr, done.stderr
        assert 'to paste:\n' + FRESH.rstrip('\n') in done.stderr, done.stderr
        # The event names the commits, as the workflow's first run of the check reads them.
        payload = event(description(BLOCK, STALE))
        payload['pull_request']['base']['sha'] = base
        payload['pull_request']['head']['sha'] = head
        code, said, wrote = run(None, event_payload=payload)
        assert code == 0 and wrote == description(BLOCK, FRESH), said
        payload['pull_request']['user']['login'] = 'dependabot[bot]'
        code, said, wrote = run(None, event_payload=payload)
        assert code == 0 and wrote is None and 'not required' in said, said
        # A bad quarantine block is judged first: nothing is written, whatever the lines block.
        code, said, wrote = run(description(BLOCK, STALE) + QBEGIN + '\n**Quarantined tests '
                                'added: 1**\n' + QEND + '\n')
        assert code == 1 and wrote is None and 'remove the af-pr-quarantine block' in said, said
        # The refresh renders from commits: without them it is refused before anything runs.
        code, said, wrote = run(description(BLOCK, STALE), '--no-diff')
        assert code == 2 and wrote is None and 'drop --no-diff' in said, said
        source = tmp / 'body.md'
        done = subprocess.run([sys.executable, '-I', str(SCRIPT), '--body', str(source),
                               '--refresh-into', str(into)], capture_output=True, text=True,
                              env=GIT_ENV)
        assert done.returncode == 2 and 'give --diff BASE HEAD' in done.stderr, done.stderr
        assert not into.exists()
        # The same event-range refresh maintains every nested leaf, even when the
        # top-level and crate totals still match. Inline cfg(test) is path-based main code.
        files = {'crates/a/src/lib.rs': '#[cfg(test)]\nmod tests {}\n',
                 'crates/a/src/tests.rs': 'test\n',
                 'crates/a/tests/data.txt': 'fixture\n',
                 'crates/b|c/src/lib.rs': 'main\n'}
        for name, text in files.items():
            path = repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding='utf-8')
        git('add', '-A')
        git('commit', '-qm', 'crate additions')
        head = git('rev-parse', 'HEAD')
        # A new base-side commit must not enter the report.
        git('checkout', '-qb', 'base-advanced', base)
        (repo / 'unrelated.txt').write_text('base only\n', encoding='utf-8')
        git('add', '-A')
        git('commit', '-qm', 'base advanced')
        base = git('rev-parse', 'HEAD')
        enriched = ('<!-- af-pr-lines:v1 -->\n**Lines added: 17**\n\n'
                    '| Area | Changes | + | − | Share of additions |\n|:--|--:|:--|:--|:--|\n'
                    '| **docs** | **+12/−0** | **████████████** |  | **71%** |\n'
                    '| **crates** | **+5/−0** | **█████** |  | **29%** |\n'
                    '| &nbsp;&nbsp;&nbsp;&nbsp;**a** | **+4/−0** | **████████████** |  | **80%** |\n'
                    '| &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;main | +2/−0 | ████████████ |  | 50% |\n'
                    '| &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;other | +1/−0 | ██████ |  | 25% |\n'
                    '| &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;tests | +1/−0 | ██████ |  | 25% |\n'
                    '| &nbsp;&nbsp;&nbsp;&nbsp;**b&#124;c** | **+1/−0** | **███** |  | **20%** |\n'
                    '| &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;main | +1/−0 | ████████████ |  | 100% |\n'
                    '<!-- /af-pr-lines -->\n')
        stale_split = (enriched.replace('+2/−0', '+1/−0')
                       .replace('tests | +1/−0', 'tests | +2/−0'))
        payload = event(description(BLOCK, stale_split))
        payload['pull_request']['base']['sha'] = base
        payload['pull_request']['head']['sha'] = head
        code, said, wrote = run(None, event_payload=payload)
        assert code == 0 and wrote == description(BLOCK, enriched), (said, wrote)
        code, said, wrote = run(description(BLOCK, enriched))
        assert code == 0 and wrote is None and 'figures match' in said, said
        # A directory-only block is stale as well; no crate row can be silently omitted.
        overview = '\n'.join(line for line in enriched.splitlines() if not line.startswith('| &nbsp;')) + '\n'
        code, said, wrote = run(description(BLOCK, overview))
        assert code == 0 and wrote == description(BLOCK, enriched), (said, wrote)
        for stale_nested in [
                enriched.replace('| &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;other | +1/−0 | ██████ |  | 25% |\n', ''),
                enriched.replace('25%', '6%'),
                enriched.replace('/−0', '/−1'),
                enriched.replace('**+4/−0**', '**+3/−0**')]:
            code, said, wrote = run(description(BLOCK, stale_nested))
            assert code == 0 and wrote == description(BLOCK, enriched), (said, wrote)
        # With refresh disabled, the category-only mismatch fails the real checker.
        source.write_text(description(BLOCK, stale_split), encoding='utf-8')
        done = subprocess.run([sys.executable, '-I', str(SCRIPT), '--body', str(source),
                               '--diff', base, head, '--repo', str(repo)],
                              capture_output=True, text=True, env=GIT_ENV)
        assert done.returncode == 1 and 'replace it with' in done.stderr, done.stderr
        assert enriched.strip().split('\n', 1)[1].rsplit('\n', 1)[0] in done.stderr, done.stderr
        # A valid-looking stale + bar alone is also refreshed, without changing a count.
        stale_bar = enriched.replace('**█████**', '**▏**')
        assert stale_bar != enriched
        code, said, wrote = run(description(BLOCK, stale_bar))
        assert code == 0 and wrote == description(BLOCK, enriched), (said, wrote)
        # Deleted counts are part of canonical equality even with unchanged additions.
        # Delete a base file to make a genuinely deletion-only PR against that base.
        git('checkout', '-qb', 'delete-only', base)
        (repo / 'README.md').unlink()
        git('add', '-A')
        git('commit', '-qm', 'delete only')
        head = git('rev-parse', 'HEAD')
        deletion = ('<!-- af-pr-lines:v1 -->\n**Lines added: 0**\n\n'
                    '| Area | Changes | + | − | Share of additions |\n|:--|--:|:--|:--|:--|\n'
                    '| **README.md** | **+0/−1** |  | **████████████** | **—** |\n<!-- /af-pr-lines -->\n')
        for bad in ['**', '***', '****']:
            malformed = deletion.replace(' |  | ', ' | ' + bad + ' | ', 1)
            assert malformed != deletion
            before = description(BLOCK, malformed)
            rendered = deletion.split('\n', 1)[1].rsplit('<!-- /af-pr-lines -->', 1)[0].strip()
            assert module.lines_problems(before, rendered), bad
            code, said, wrote = run(before)
            assert code == 0 and wrote == description(BLOCK, deletion), (bad, said, wrote)
        for stale in [deletion.replace('/−1', '/−2'),
                      deletion.replace('**████████████**', '**▏**'), LINES,
                      '<!-- af-pr-lines:v1 -->\n**Lines added: 0**\n\n'
                      '| Directory | Added | Share |\n|:--|--:|:--|\n'
                      '| README.md | 1 | █ 100% |\n<!-- /af-pr-lines -->\n']:
            code, said, wrote = run(description(BLOCK, stale))
            assert code == 0 and wrote == description(BLOCK, deletion), (said, wrote)
        code, said, wrote = run(description(BLOCK, deletion))
        assert code == 0 and wrote is None and 'figures match' in said, said
        # Valid Git file/directory conversions used to generate duplicate displayed names.
        # Refresh from exact event commits, then accept the repaired body unchanged.
        for path, nested in [('crates', 'crates/a/src/lib.rs'),
                             ('crates/a', 'crates/a/src/lib.rs')]:
            if (repo / 'crates').exists():
                git('rm', '-qr', 'crates')
            target = repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text('old one\nold two\n', encoding='utf-8')
            literal = repo / (path + ' (file)')
            literal.write_text('literal\n', encoding='utf-8')
            git('add', '-A')
            git('commit', '-qm', 'file baseline')
            base = git('rev-parse', 'HEAD')
            git('rm', '-q', path)
            target = repo / nested
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text('new one\nnew two\nnew three\n', encoding='utf-8')
            literal.write_text('literal\nextra\n', encoding='utf-8')
            git('add', '-A')
            git('commit', '-qm', 'directory conversion')
            head = git('rev-parse', 'HEAD')
            name = path.split('/')[-1]
            indent = '&nbsp;' * (4 if path == 'crates/a' else 0)
            rows = [f'| **{name}** | **+3/−0** | **████████████** |  | **75%** |',
                    '| &nbsp;&nbsp;&nbsp;&nbsp;**a** | **+3/−0** | **████████████** |  | **100%** |',
                    '| &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;main | +3/−0 | ████████████ |  | 100% |',
                    '| **&#34;crates&#32;(file)&#34;** | **+1/−0** | **████** |  | **25%** |',
                    '| **&#34;crates&#32;(file2)&#34;** | **+0/−2** |  | **████████** | **0%** |']
            if indent:
                rows = ['| **crates** | **+4/−2** | **████████████** | **██████** | **100%** |',
                        f'| {indent}**a** | **+3/−0** | **████████████** |  | **75%** |', rows[2],
                        f'| {indent}&#34;a&#32;(file)&#34; | +1/−0 | ████ |  | 25% |',
                        f'| {indent}&#34;a&#32;(file2)&#34; | +0/−2 |  | ████████ | 0% |']
            expected = ('<!-- af-pr-lines:v1 -->\n**Lines added: 4**\n\n'
                        '| Area | Changes | + | − | Share of additions |\n|:--|--:|:--|:--|:--|\n'
                        + '\n'.join(rows) + '\n<!-- /af-pr-lines -->\n')
            stale = expected.replace('(file2)', '(file)').replace('/−2', '/−9')
            payload = event(description(BLOCK, stale))
            payload['pull_request']['base']['sha'] = base
            payload['pull_request']['head']['sha'] = head
            code, said, wrote = run(None, event_payload=payload)
            assert code == 0 and wrote == description(BLOCK, expected), (said, wrote, expected)
            code, said, wrote = run(description(BLOCK, expected))
            assert code == 0 and wrote is None and 'figures match' in said, said
    return len(cases) + len(nowhere) + len(runs) + 2


def workflow_contract():
    # Use the repository's workflow scanner. It keeps checks independent of PyYAML.
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(ROOT / 'scripts/performance'))
    from tests import test_workflow as workflow

    text = (ROOT / '.github/workflows/pr-report.yml').read_text(encoding='utf-8')
    trigger = text.split('\non:\n', 1)[1].split('\npermissions:', 1)[0].strip()
    assert trigger == ('pull_request_target:\n'
                       '    types: [opened, edited, synchronize, reopened, ready_for_review]')
    assert '\npermissions: {}\n' in text
    jobs = workflow.jobs(text)
    native, afl = jobs['report'], jobs['afl-report']
    assert workflow.key(native, 'name') == 'af task report'
    assert workflow.key(native, 'needs') == 'afl-report'
    assert workflow.key(native, 'if') == '${{ !cancelled() }}'
    assert '      pull-requests: write' in native
    native_steps = workflow.steps(native)
    native_check = native_steps[-2]
    native_script = workflow.block(native_check, 'run')
    checker_calls = [line for line in native_script.splitlines()
                     if 'python3 scripts/check-pr-report.py' in line]
    assert len(checker_calls) == 3 and all('"${report_args[@]}"' in call for call in checker_calls)
    assert '          ref: ${{ github.event.pull_request.base.sha }}' in native_steps[0]
    gate = native_steps[-1]
    assert '        if: ${{ !cancelled() }}' in gate
    verdict_env = {
        'AFL_RESULT': '${{ needs.afl-report.result }}',
        'AFL_VERDICT': '${{ needs.afl-report.outputs.verdict }}',
    }
    assert workflow.env(gate) == verdict_env
    assert {key: value for key, value in workflow.env(native_check).items()
            if key.startswith('AFL_')} == {
        **verdict_env,
        'AFL_BODY_SHA256': '${{ needs.afl-report.outputs.body-sha256 }}',
    }
    verdict_cases = (
        ('success', 'verified', 0),
        ('success', 'not-required', 0),
        ('success', '', 1),
        ('failure', '', 1),
        ('skipped', '', 1),
        ('cancelled', '', 1),
        ('failure', 'verified', 1),
    )
    for result, verdict, code in verdict_cases:
        tested = subprocess.run(
            ['bash', '-e', '-c', workflow.block(gate, 'run')],
            env={'AFL_RESULT': result, 'AFL_VERDICT': verdict},
            capture_output=True, text=True)
        assert tested.returncode == code, (result, verdict, tested.stderr)
    native_cases = (
        ('success', 'verified', True, 0, 'satisfied by the verified signed AFL run report'),
        ('success', 'verified', False, 1, 'differs from the event description'),
        ('success', 'not-required', True, 1, 'no af task report block'),
        ('success', '', True, 1, 'no af task report block'),
        ('failure', 'verified', True, 1, 'no af task report block'),
    )
    with tempfile.TemporaryDirectory() as tmp:
        body = '<!-- afl-run-report@1 fixture -->\n\n' + INTRO + LINES
        path = Path(tmp) / 'event.json'
        path.write_text(json.dumps(event(body)), encoding='utf-8')
        digest = hashlib.sha256(body.encode('utf-8')).hexdigest()
        for result, verdict, matches, code, diagnostic in native_cases:
            tested = subprocess.run(
                ['bash', '-e', '-c', native_script], cwd=ROOT, capture_output=True, text=True,
                env={**os.environ, 'AFL_RESULT': result, 'AFL_VERDICT': verdict,
                     'AFL_BODY_SHA256': digest if matches else '0' * 64,
                     'RUNNER_TEMP': tmp, 'GITHUB_EVENT_PATH': str(path),
                     'PYTHONDONTWRITEBYTECODE': '1'})
            said = tested.stdout + tested.stderr
            assert tested.returncode == code and diagnostic in said, (result, verdict, said)
    assert '      pull-requests: write' not in afl
    permissions = afl[afl.index('    permissions:') + 1:afl.index('    env:')]
    assert permissions == ['      contents: read', '      pull-requests: read']
    checkout, classify, build, fetch, live, verify = workflow.steps(afl)
    assert '          ref: ${{ github.event.pull_request.base.sha }}' in checkout
    assert '          persist-credentials: false' in checkout
    assert '          fetch-depth: 0' in checkout
    assert checkout[0].startswith('      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1')
    assert "      - name: Determine whether signed AFL evidence is required" in classify
    assert 'scripts/check-afl-pr-report.py' in workflow.block(classify, 'run')
    assert '--classify "$GITHUB_OUTPUT"' in workflow.block(classify, 'run')
    assert 'cargo build --locked --bin af' in workflow.block(build, 'run')
    assert 'GH_TOKEN' not in workflow.env(build)
    assert workflow.env(fetch)['HEAD_SHA'] == '${{ github.event.pull_request.head.sha }}'
    assert 'refs/pull/$NUMBER/head' in workflow.block(fetch, 'run')
    assert 'git cat-file -e "$HEAD_SHA^{commit}"' in workflow.block(fetch, 'run')
    assert 'checkout' not in workflow.block(fetch, 'run')
    assert 'gh api "repos/$REPO/pulls/$NUMBER"' in '\n'.join(live)
    assert '--live "$RUNNER_TEMP/afl-pr.json"' in workflow.block(verify, 'run')
    assert '--af target/debug/af' in workflow.block(verify, 'run')
    assert '--verdict "$GITHUB_OUTPUT"' in workflow.block(verify, 'run')
    assert '        id: verify' in verify
    assert '      verdict: ${{ steps.verify.outputs.verdict }}' in afl
    assert '      body-sha256: ${{ steps.verify.outputs.body-sha256 }}' in afl
    assert 'GH_TOKEN' not in workflow.env(verify)
    assert workflow.key(afl, 'if') is None and not any('        if:' in line for line in verify)
    return len(verdict_cases) + len(native_cases)


def hosted_afl_verification(af):
    """Use only local Git objects and public fixture material from an AFL publication."""
    fixture = json.loads((ROOT / 'fixtures/afl-approval/hosted-publication.json').read_bytes())
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        home = root / 'home'
        home.mkdir()
        unavailable = home / 'unavailable'
        unavailable.touch()
        env = {
            'PATH': os.defpath, 'HOME': str(home), 'XDG_STATE_HOME': str(unavailable),
            'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1',
        }

        def run(args, *, data=None, code=0):
            result = subprocess.run(args, cwd=repo, env=env, input=data, capture_output=True)
            assert result.returncode == code, (args, result.stdout, result.stderr)
            return result.stdout

        def git(*args, data=None):
            return run(['git', *args], data=data).strip().decode()

        def attach(payload, signature):
            path = root / 'payload.json'
            path.write_text(json.dumps(payload), encoding='utf-8')
            sig = root / 'publisher.sig'
            sig.write_text(signature, encoding='utf-8')
            return run([af, 'lang', 'run-report', 'attach', path, sig]).decode()

        def check_hosted(pr, *, code=0, live=None, diagnostic=None, required=None, verdict=None):
            event_file = root / 'event.json'
            event_file.write_text(json.dumps({'pull_request': pr}), encoding='utf-8')
            command = [sys.executable, '-I', ROOT / 'scripts/check-afl-pr-report.py',
                       '--event', event_file, '--repository', repository]
            output = root / 'classification'
            if required is None:
                command.extend(['--af', af])
            else:
                output.unlink(missing_ok=True)
                command.extend(['--classify', output])
            if live is not None:
                live_file = root / 'live.json'
                live_file.write_text(json.dumps(live), encoding='utf-8')
                command.extend(['--live', live_file])
            verdict_file = root / 'verdict'
            verdict_file.unlink(missing_ok=True)
            if live is not None and required is None:
                command.extend(['--verdict', verdict_file])
            result = subprocess.run(command, cwd=repo, env=env, capture_output=True, text=True)
            assert result.returncode == code, (result.stdout, result.stderr)
            if verdict is None:
                assert not verdict_file.exists()
            else:
                assert verdict_file.read_text() == f'verdict={verdict}\n'
            if diagnostic:
                assert diagnostic in result.stdout + result.stderr, (result.stdout, result.stderr)
            if required is not None:
                assert output.read_text() == f'required={str(required).lower()}\n'

        for label, sample in fixture.items():
            repo = root / label
            repo.mkdir()
            git('init', '-q', '--object-format=sha1', '-b', 'main')
            git('fast-import', '--quiet', data=''.join(sample['git']).encode())
            pr = sample['pull_request']
            repository = pr['base']['repo']['full_name']
            base = pr['base']['sha']
            git('checkout', '-q', '--detach', base)
            assert not (repo / 'first').exists()
            assert git('rev-parse', 'refs/heads/candidate') == pr['head']['sha']
            pr['body'] = attach(sample['payload'], sample['signature'])
            if label == 'wrong_anchor':
                check_hosted(pr, live=pr, code=1, diagnostic='signed AFL envelope did not verify')
                continue
            check_hosted(pr, required=True)
            # The verifier reads immutable base blobs even with misleading working tree files.
            (repo / '.af/afl-pr-report/publisher-login').write_text('different-publisher\n')
            check_hosted(pr, live=pr, diagnostic='Verified afl/run-report@1', verdict='verified')
            git('restore', '--', '.af/afl-pr-report/publisher-login')

            # Verified evidence replaces the legacy block. What and Why can follow the
            # signed prefix, which the lines refresh preserves byte for byte.
            event_file = root / 'event.json'
            refreshed = root / 'refreshed.md'
            native = [sys.executable, '-I', SCRIPT, '--event', event_file]
            signed = pr['body']
            pr['body'] += '\n' + INTRO
            check_hosted(pr, live=pr, diagnostic='Verified afl/run-report@1', verdict='verified')
            event_file.write_text(json.dumps({'pull_request': pr}), encoding='utf-8')
            run(native, code=1)
            native.append('--afl-verified')
            run([*native, '--refresh-into', refreshed])
            live = dict(pr, body=refreshed.read_text(encoding='utf-8'))
            assert live['body'].startswith(signed + '\n' + INTRO)
            assert '<!-- af-task-report:v1 -->' not in live['body']
            check_hosted(pr, live=live, diagnostic='Verified afl/run-report@1', verdict='verified')
            event_file.write_text(json.dumps({'pull_request': live}), encoding='utf-8')
            assert b'figures match' in run(native)

            # A different candidate commit exists in Git, but the report approves the original.
            changed = git('rev-parse', pr['head']['sha'] + '^')
            check_hosted(dict(pr, head=dict(pr['head'], sha=changed)),
                         code=1, diagnostic='signed AFL envelope did not verify')
            check_hosted(pr, live=dict(pr, head=dict(pr['head'], sha=changed)),
                         code=1, diagnostic='pull request commits or refs changed')

            tampered = dict(sample['payload'], checks_digest='sha256:' + 'b' * 64)
            check_hosted(dict(pr, body=attach(tampered, sample['tampered_checks_signature'])),
                         code=1, diagnostic='signed AFL envelope did not verify')
            check_hosted(dict(pr, body=BLOCK), code=1, diagnostic='expected one signed AFL envelope')
            check_hosted(dict(pr, body=BLOCK, head=dict(pr['head'], ref='ordinary')),
                         code=1, diagnostic='requires the configured publisher')
            # In shared-maintainer mode, ordinary non-AFL PRs by the publisher do not require AFL
            # evidence, while af-publication/* branches and AFL-claimed PRs still verify strictly.
            (repo / '.af/afl-pr-report/publisher-mode').write_text('shared-maintainer\n')
            git('add', '.af/afl-pr-report/publisher-mode')
            git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                'commit', '-q', '-m', 'enable shared-maintainer publisher mode')
            shared_base = git('rev-parse', 'HEAD')
            shared_pr = dict(pr, base=dict(pr['base'], sha=shared_base))
            check_hosted(dict(shared_pr, body=BLOCK, head=dict(shared_pr['head'], ref='ordinary')),
                         code=0, required=False, diagnostic='not required for this pull request')
            check_hosted(dict(shared_pr, body=BLOCK, head=dict(shared_pr['head'], ref='release/v0.16.0')),
                         code=0, required=False, diagnostic='not required for this pull request')
            check_hosted(dict(shared_pr, body=BLOCK), code=1, diagnostic='expected one signed AFL envelope')
            check_hosted(dict(shared_pr, body=signed, head=dict(shared_pr['head'], ref='ordinary')),
                         code=1, diagnostic='requires the configured publisher')
            (repo / '.af/afl-pr-report/publisher-mode').write_text('invalid-mode\n')
            git('add', '.af/afl-pr-report/publisher-mode')
            git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                'commit', '-q', '-m', 'invalid publisher mode')
            bad_mode_base = git('rev-parse', 'HEAD')
            check_hosted(dict(pr, base=dict(pr['base'], sha=bad_mode_base)),
                         code=1, diagnostic='invalid publisher mode')
            git('checkout', '-q', '--detach', base)
            check_hosted(pr, live=dict(pr, body=BLOCK),
                         code=1, diagnostic='expected one signed AFL envelope')
            check_hosted(dict(pr, body=attach(sample['payload'], 'unsigned')),
                         code=1, diagnostic='signed AFL envelope did not verify')
            different_ref = 'af-publication/' + '0' * 64
            check_hosted(dict(pr, head=dict(pr['head'], ref=different_ref)),
                         code=1, diagnostic='signed AFL envelope did not verify')
            check_hosted(dict(pr, user={'login': 'other'}),
                         code=1, diagnostic='requires the configured publisher')
            check_hosted(dict(pr, body=signed + '\nAnother commit was approved.\n'),
                         code=1, diagnostic='unexpected text after the signed AFL report')
            check_hosted(dict(pr, body=signed + '\n## What\n\nPaginate the listing.\n'),
                         code=1, diagnostic='expected What and Why sections')
            check_hosted(dict(pr, body=signed + '\n' + BLOCK + '\n' + INTRO),
                         code=1, diagnostic='unexpected text after the signed AFL report')
            check_hosted(dict(pr, head=dict(pr['head'], repo={'full_name': 'fork/afactory'})),
                         code=1, diagnostic='requires the configured publisher')
            wrong_repository = dict(pr, head=dict(pr['head'], repo={'full_name': 'fork/afactory'}))
            check_hosted(pr, live=wrong_repository, code=1, diagnostic='pull request commits or refs changed')
            check_hosted(pr, live=dict(pr, number=pr['number'] + 1), code=1,
                         diagnostic='pull request commits or refs changed')
            ordinary = dict(wrong_repository, body=BLOCK, user={'login': 'other'})
            check_hosted(ordinary, live=ordinary,
                         diagnostic='not required for this pull request', verdict='not-required')

            # Use a fresh checkout of an unconfigured base. Its publication namespace
            # still requires evidence; an ordinary fork does not need that configuration.
            git('checkout', '-q', '--detach', changed)
            check_hosted(pr, code=1, diagnostic='checkout must be the event base commit')
            unconfigured = git('mktree', data=b'')
            empty_base = git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                             'commit-tree', unconfigured, data=b'Unconfigured base\n')
            git('checkout', '-q', '--detach', empty_base)
            pr['base']['sha'] = empty_base
            check_hosted(dict(pr, body=BLOCK), code=1, diagnostic='trusted base setup is missing')
            fork = dict(pr, body=BLOCK, user=None, head=dict(pr['head'], repo=None))
            check_hosted(fork, diagnostic='not required for this pull request', required=False)
        assert list(home.iterdir()) == [unavailable]
    print('hosted AFL report: verified the signed envelope and rejected mismatched evidence')


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--af':
        hosted_afl_verification(Path(sys.argv[2]).resolve())
    else:
        main()
