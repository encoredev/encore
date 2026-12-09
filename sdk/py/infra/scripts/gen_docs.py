"""Generate the Python SDK's API reference from its source.

Writes one MDX page per public module of the ``encore`` package to the
directory ``--out`` names (``docs/py/runtime`` in the repository), which the
docs site fetches. ``cargo xtask docs`` runs it as::

    uv run --locked --group docs python scripts/gen_docs.py --out <dir>

griffe reads the source without importing it, so the native runtime need not
be built. A module's public names are its ``__all__``, or, without one, the
names it defines that don't start with ``_``. A name re-exported from a
private module is documented on the public module that exports it; one
re-exported from another public module links to where that module documents
it. The pages follow the docs site's contract: frontmatter with only
``title`` and ``toc``, ``##`` per group and ``###`` per symbol with its
source link on the line after the heading, and nothing else of JSX.
"""

from __future__ import annotations

import argparse
import logging
import re
import sys
import textwrap
from dataclasses import dataclass, field
from pathlib import Path
from typing import Optional, Union

import griffe

#: The package documented, and where its source is, relative to this file.
PACKAGE = "encore"

# How the SDK's Google docstrings are read. A Returns or Yields section is one
# description of the one value returned: by default griffe makes each of its
# lines an item of its own, so a wrapped sentence is listed as several values.
PARSER_OPTIONS: griffe.GoogleOptions = {"returns_multiple_items": False}
SOURCE_ROOT = Path(__file__).resolve().parent.parent

#: Where a source link points: the package's directory on ``main``, Encore v2's upstream.
SOURCE_URL = "https://github.com/encoredev/encore/blob/main/sdk/py/infra/"

#: Where the pages are served, and so where links between them point.
PAGE_URL = "/py/runtime/"

#: Modules that aren't imported by an app, so have no page: the pytest plugin
#: pytest loads by its entry point, and the backend Django loads by its
#: ``ENGINE`` setting.
SKIPPED_MODULES = {"encore.testing.pytest_plugin", "encore.django.base"}

#: Pages whose slug is the concept's, the same in every SDK's reference,
#: rather than one derived from the module's path.
SLUGS = {
    "encore": "encore-dev",
    "encore.logs": "log",
}

#: The dunder methods documented, when they have a docstring.
DOCUMENTED_DUNDERS = ("__init__", "__call__")

#: Signatures longer than this are written one parameter per line.
LINE_LENGTH = 88

#: An attribute's value is shown in its signature when no longer than this.
MAX_VALUE_LENGTH = 120

#: The groups a page's symbols are in, in page order.
GROUPS = ("Classes", "Exceptions", "Functions", "Attributes")

Documented = Union[griffe.Class, griffe.Function, griffe.Attribute]


@dataclass
class Entry:
    """A symbol on a page.

    Attributes:
        name: The name the module exports it by.
        obj: The symbol, where it is defined.
        home: Where it is documented, when that is another page: its page's
            slug and its heading there.
    """

    name: str
    obj: Documented
    home: Optional[tuple[str, str]] = None


@dataclass
class Page:
    """A module's page.

    Attributes:
        module: The module.
        slug: The page's file name, without extension.
        entries: Its symbols.
        submodules: The public modules under it with pages of their own.
    """

    module: griffe.Module
    slug: str
    entries: list[Entry] = field(default_factory=list)
    submodules: list[griffe.Module] = field(default_factory=list)


def main() -> int:
    """Generate the pages into the directory ``--out`` names."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", required=True, type=Path, help="the pages' directory")
    args = parser.parse_args()

    # griffe warns about docstrings it can't match to signatures; the pages
    # render what they say anyway.
    logging.getLogger("griffe").setLevel(logging.ERROR)
    package = griffe.load(
        PACKAGE,
        search_paths=[str(SOURCE_ROOT)],
        docstring_parser="google",
        docstring_options=PARSER_OPTIONS,
        resolve_aliases=True,
        resolve_external=False,
    )
    if not isinstance(package, griffe.Module):
        raise SystemExit(f"{PACKAGE} is not a module")

    add_comment_docstrings(package)
    pages = collect(package)
    out: Path = args.out
    out.mkdir(parents=True, exist_ok=True)
    for stale in out.glob("*.mdx"):
        stale.unlink()
    # Twice: a link's anchor is the one its heading takes on the page, which
    # the docs site numbers when an earlier heading took it (``browser()``
    # after ``Browser``), and only the rendered page says.
    first = Renderer(pages)
    anchors = {page.slug: heading_anchors(first.page(page)) for page in pages}
    renderer = Renderer(pages, anchors)
    for page in pages:
        (out / f"{page.slug}.mdx").write_text(renderer.page(page), encoding="utf-8")
    print(f"wrote {len(pages)} pages to {out}", file=sys.stderr)
    return 0


# Collecting the pages.


def add_comment_docstrings(obj: griffe.Object) -> None:
    """Give attributes documented by ``#:`` comments those as docstrings.

    griffe reads an attribute's docstring from the string after it; the SDK
    also documents attributes with ``#:`` comments before them, as Sphinx
    reads them.
    """
    for member in obj.members.values():
        if member.is_alias:
            continue
        if isinstance(member, (griffe.Module, griffe.Class)):
            add_comment_docstrings(member)
        elif (
            isinstance(member, griffe.Attribute)
            and member.docstring is None
            and member.lineno
        ):
            lines = source_lines(member.filepath)
            comment: list[str] = []
            i = member.lineno - 2
            while i >= 0 and lines[i].strip().startswith("#:"):
                comment.insert(0, lines[i].strip()[2:].strip())
                i -= 1
            if comment:
                member.docstring = griffe.Docstring(
                    "\n".join(comment),
                    lineno=i + 2,
                    parent=member,
                    parser="google",
                    parser_options=PARSER_OPTIONS,
                )


_SOURCES: dict[Path, list[str]] = {}


def source_lines(path: Union[Path, list[Path]]) -> list[str]:
    """A source file's lines."""
    if isinstance(path, list):
        return []
    if path not in _SOURCES:
        _SOURCES[path] = path.read_text(encoding="utf-8").split("\n")
    return _SOURCES[path]


def is_public_module(module: griffe.Module) -> bool:
    """Whether a module has a page, or its submodules may."""
    parts = module.path.split(".")
    return (
        not any(part.startswith("_") for part in parts)
        and not module.path.startswith(f"{PACKAGE}.internal")
        and module.path not in SKIPPED_MODULES
    )


def submodules(module: griffe.Module) -> list[griffe.Module]:
    """The public modules defined in a package, by path."""
    found = [
        m
        for m in module.modules.values()
        if isinstance(m, griffe.Module) and is_public_module(m)
    ]
    return sorted(found, key=lambda m: m.path)


def slug_of(path: str) -> str:
    """A module's page slug."""
    if path in SLUGS:
        return SLUGS[path]
    return path.removeprefix(f"{PACKAGE}.").replace(".", "-").replace("_", "-").lower()


def exported_names(module: griffe.Module) -> list[str]:
    """The names a module makes public, other than its modules."""
    if module.exports is not None:
        names = [e if isinstance(e, str) else e.name for e in module.exports]
    else:
        names = [
            name
            for name, member in module.members.items()
            if not name.startswith("_") and not member.is_alias
        ]
    public = []
    for name in names:
        member = module.members.get(name)
        if member is None or member.is_module:
            continue
        if isinstance(member, griffe.Alias) and member.target.is_module:
            continue
        public.append(name)
    return public


def documented(obj: Union[griffe.Object, griffe.Alias]) -> Optional[Documented]:
    """The symbol, where it is defined, if it is one a page documents."""
    target = obj.final_target if isinstance(obj, griffe.Alias) else obj
    if isinstance(target, (griffe.Class, griffe.Function)):
        return target
    if isinstance(target, griffe.Attribute) and not is_type_variable(target):
        return target
    return None


def assigned_class(attr: griffe.Attribute) -> Optional[griffe.Class]:
    """The class an attribute names, as ``ObjectsError = _native.ObjectsError``.

    The native runtime's classes are bound to public names so; the name
    is documented as the class, with the bases its stub gives it.
    """
    value = attr.value
    if not isinstance(value, (griffe.ExprName, griffe.ExprAttribute)):
        return None
    try:
        target = attr.modules_collection[value.canonical_path]
    except (KeyError, griffe.AliasResolutionError, griffe.CyclicAliasError):
        return None
    if isinstance(target, griffe.Alias):
        target = target.final_target
    return target if isinstance(target, griffe.Class) else None


def is_type_variable(attr: griffe.Attribute) -> bool:
    """Whether an attribute is a type variable, which has no docs of its own."""
    value = str(attr.value or "")
    return (
        re.match(
            r"(typing\.|typing_extensions\.)?(TypeVar|ParamSpec|TypeVarTuple)\(", value
        )
        is not None
    )


def collect(package: griffe.Module) -> list[Page]:
    """Every page, by title, with the symbols each documents."""
    pages: list[Page] = []

    def walk(module: griffe.Module) -> None:
        pages.append(Page(module, slug_of(module.path), submodules=submodules(module)))
        for sub in submodules(module):
            walk(sub)

    walk(package)
    by_module = {page.module.path: page for page in pages}

    # Where each symbol is documented: the page of the public module that
    # defines it, if it exports it; otherwise the page of the shortest-pathed
    # public module that does.
    exports: dict[str, list[tuple[Page, str, Documented]]] = {}
    for page in pages:
        for name in exported_names(page.module):
            obj = documented(page.module.members[name])
            if obj is not None:
                exports.setdefault(obj.path, []).append((page, name, obj))
    homes: dict[str, tuple[Page, str]] = {}
    for path, exporters in exports.items():
        defining = by_module.get(
            exporters[0][2].parent.path if exporters[0][2].parent else ""
        )
        own = [e for e in exporters if e[0] is defining]
        page, name, _ = (
            own[0]
            if own
            else min(exporters, key=lambda e: (len(e[0].module.path), e[0].module.path))
        )
        homes[path] = (page, name)

    for page in pages:
        for name in exported_names(page.module):
            obj = documented(page.module.members[name])
            if obj is None:
                continue
            home_page, home_name = homes[obj.path]
            home = None if home_page is page else (home_page.slug, home_name)
            page.entries.append(Entry(name, obj, home))

    # A page with nothing to say has no page.
    kept = [p for p in pages if p.entries or (p.submodules and p.module.docstring)]
    kept_paths = {p.module.path for p in kept}
    for page in kept:
        page.submodules = [m for m in page.submodules if m.path in kept_paths]
    return sorted(kept, key=lambda p: p.module.path)


# Rendering.


def anchor(heading: str) -> str:
    """The anchor the docs site gives a heading (github-slugger's)."""
    return re.sub(r"[^\w\- ]", "", heading.lower()).replace(" ", "-")


def heading_anchors(markdown: str) -> dict[str, str]:
    """The anchor of each symbol heading (``###``, ``####``) on a page.

    Args:
        markdown: The rendered page.

    Returns:
        Each symbol heading's text, mapped to its anchor: github-slugger's,
        which numbers an anchor an earlier heading on the page took.
    """
    anchors: dict[str, str] = {}
    seen: dict[str, int] = {}
    fence = ""
    for line in markdown.splitlines():
        if fence:
            if line.startswith(fence) and not line.strip("`"):
                fence = ""
            continue
        opening = re.match(r"`{3,}", line)
        if opening:
            fence = opening.group(0)
            continue
        heading = re.match(r"(#{1,6}) (.+)$", line)
        if heading is None:
            continue
        text = heading.group(2)
        base = slug = anchor(text)
        while slug in seen:
            seen[base] += 1
            slug = f"{base}-{seen[base]}"
        seen[slug] = 0
        if len(heading.group(1)) in (3, 4):
            anchors.setdefault(text, slug)
    return anchors


def group_of(entry: Entry) -> str:
    """The group a symbol is listed under."""
    obj = entry.obj
    if isinstance(obj, griffe.Attribute):
        obj = assigned_class(obj) or obj
    if isinstance(obj, griffe.Class):
        return "Exceptions" if is_exception(obj) else "Classes"
    if isinstance(obj, griffe.Function):
        return "Functions"
    return "Attributes"


def is_exception(cls: griffe.Class) -> bool:
    """Whether a class is an exception, by its bases' names."""
    for base in cls.resolved_bases:
        if isinstance(base, griffe.Class) and is_exception(base):
            return True
    return any(re.search(r"(Error|Exception)\b", str(base)) for base in cls.bases)


def source_link(obj: Documented) -> str:
    """The URL of a symbol's definition."""
    path = obj.relative_package_filepath.as_posix()
    return f"{SOURCE_URL}{path}#L{obj.lineno}"


class Renderer:
    """Renders pages, linking to the symbols they document."""

    def __init__(
        self, pages: list[Page], anchors: Optional[dict[str, dict[str, str]]] = None
    ) -> None:
        """Know every page's symbols, to link to them.

        Args:
            pages: The pages.
            anchors: Each page's symbol headings' anchors, by its slug (see
                `heading_anchors`); without them, a heading's own slug.
        """
        self.pages = pages
        self.anchors = anchors or {}
        #: Where each documented symbol is, by its paths: the module's path
        #: and name, and where it is defined.
        self.targets: dict[str, str] = {}
        for page in pages:
            self.targets[page.module.path] = f"{PAGE_URL}{page.slug}"
            for entry in page.entries:
                if entry.home is not None:
                    continue
                url = f"{PAGE_URL}{page.slug}#{self.anchor_on(page.slug, entry.name)}"
                self.targets[f"{page.module.path}.{entry.name}"] = url
                self.targets.setdefault(entry.obj.path, url)
                if isinstance(entry.obj, griffe.Class):
                    for member in class_members(entry.obj):
                        heading = f"{entry.name}.{member.name}"
                        member_url = f"{PAGE_URL}{page.slug}#{self.anchor_on(page.slug, heading)}"
                        self.targets[f"{page.module.path}.{heading}"] = member_url
                        self.targets.setdefault(member.path, member_url)
        #: The page being rendered: its own symbols are linked by name.
        self.current: Optional[Page] = None

    def anchor_on(self, slug: str, heading: str) -> str:
        """The anchor of a symbol heading on the page ``slug`` names."""
        return self.anchors.get(slug, {}).get(heading, anchor(heading))

    def page(self, page: Page) -> str:
        """A page's MDX."""
        self.current = page
        out = ["---", f'title: "{page.module.path}"', "toc: true", "---", ""]
        if page.module.docstring:
            out += [self.docstring(page.module.docstring), ""]
        groups: dict[str, list[Entry]] = {}
        for entry in page.entries:
            groups.setdefault(group_of(entry), []).append(entry)
        for group in GROUPS:
            entries = sorted(
                groups.get(group, []), key=lambda e: (e.name.lower(), e.name)
            )
            if not entries:
                continue
            out += [f"## {group}", ""]
            for entry in entries:
                out += self.entry(entry)
        if page.submodules:
            out += ["## Modules", ""]
            for sub in page.submodules:
                summary = ""
                if sub.docstring:
                    summary = ": " + self.prose(first_sentence(sub.docstring.value))
                out.append(f"- [`{sub.path}`]({PAGE_URL}{slug_of(sub.path)}){summary}")
            out.append("")
        self.current = None
        return "\n".join(out).rstrip("\n") + "\n"

    def entry(self, entry: Entry) -> list[str]:
        """A symbol's section."""
        obj = entry.obj
        out = [
            f"### {entry.name}",
            f'<SymbolSource href="{source_link(obj)}" />',
            "",
        ]
        if entry.home is not None:
            slug, home_heading = entry.home
            link = f"{PAGE_URL}{slug}#{self.anchor_on(slug, home_heading)}"
            out += [f"Re-exported from [`{module_of(obj)}.{obj.name}`]({link}).", ""]
            return out
        out += [fence(requote(signature(obj, entry.name))), ""]
        if obj.docstring:
            out += [self.docstring(obj.docstring), ""]
        if isinstance(obj, griffe.Class):
            members = enum_members(obj)
            if members:
                out += ["**Members**", ""]
                out += [self.enum_member(m) for m in members]
                out.append("")
            for member in class_members(obj):
                out += self.member(entry.name, member)
        return out

    def enum_member(self, member: griffe.Attribute) -> str:
        """An enum member's list item."""
        text = f"`{member.name}`"
        if member.value is not None:
            text += f" = {code_span(str(member.value))}"
        if member.docstring:
            description = self.prose(member.docstring.value).replace("\n", "\n  ")
            text += f": {description}"
        return f"- {text}"

    def member(self, owner: str, member: Documented) -> list[str]:
        """A class member's section."""
        out = [f"#### {owner}.{member.name}", ""]
        if not (isinstance(member, griffe.Function) and member.name == "__init__"):
            out += [fence(requote(signature(member, member.name))), ""]
        if member.docstring:
            out += [self.docstring(member.docstring), ""]
        return out

    # Docstrings.

    def docstring(self, docstring: griffe.Docstring) -> str:
        """A Google-style docstring as Markdown."""
        parts = []
        raw = raw_sections(docstring.value)
        for section in docstring.parse("google", **PARSER_OPTIONS):
            # griffe reads what comes before a colon on a Returns section's
            # first line as the value's name ("A :class:`Cursor` …" is a
            # value named "A"), or with that off, as its type. The SDK's say
            # neither: each is a description of the value the signature
            # types, rendered as written.
            title = {
                griffe.DocstringSectionKind.returns: "Returns",
                griffe.DocstringSectionKind.yields: "Yields",
            }.get(section.kind)
            if title in raw and isinstance(section.value, list) and section.value:
                value = griffe.DocstringReturn(
                    "",
                    description=raw[title],
                    annotation=section.value[0].annotation,
                )
                parts.append(f"**{title}**\n\n{self.item(value)}")
                continue
            rendered = self.section(section)
            if rendered:
                parts.append(rendered)
        return "\n\n".join(parts)

    def section(self, section: griffe.DocstringSection) -> str:
        """One section of a docstring."""
        kind = section.kind
        kinds = griffe.DocstringSectionKind
        if isinstance(section, griffe.DocstringSectionText):
            return self.prose(section.value)
        if isinstance(section, griffe.DocstringSectionAdmonition):
            # "Title:" over an indented block: an example's is code, any
            # other's prose under the title.
            title = (
                section.title or str(section.value.annotation or "Note").capitalize()
            )
            body = section.value.description
            if re.search(r"\b(example|examples|usage)$", title, re.IGNORECASE):
                return f"**{self.prose(title)}**\n\n{fence(body)}"
            return f"**{self.prose(title)}**\n\n{self.prose(body)}"
        if isinstance(section, griffe.DocstringSectionExamples):
            blocks = []
            for _, text in section.value:
                blocks.append(fence(text))
            return "**Examples**\n\n" + "\n\n".join(blocks)
        titles = {
            kinds.parameters: "Args",
            kinds.other_parameters: "Other args",
            kinds.attributes: "Attributes",
            kinds.returns: "Returns",
            kinds.yields: "Yields",
            kinds.receives: "Receives",
            kinds.raises: "Raises",
            kinds.warns: "Warns",
        }
        if kind in titles and isinstance(section.value, list):
            items = [self.item(value) for value in section.value]
            return f"**{titles[kind]}**\n\n" + "\n".join(items)
        if isinstance(section, griffe.DocstringSectionDeprecated):
            return f"**Deprecated**\n\n{self.prose(section.value.description)}"
        return ""

    def item(self, value: griffe.DocstringElement) -> str:
        """One item of an Args, Returns, Raises or similar section."""
        name = getattr(value, "name", "") or ""
        annotation = (
            requote(str(value.annotation)) if value.annotation is not None else ""
        )
        head = []
        if name and not isinstance(
            value, (griffe.DocstringRaise, griffe.DocstringWarn)
        ):
            head.append(f"`{name}`")
        if annotation:
            typed = self.code(annotation)
            head.append(f"({typed})" if head else typed)
        description = self.prose(value.description)
        text = " ".join(head)
        if text and description:
            text += ": " + description
        else:
            text = text or description
        lines = text.split("\n")
        return "\n".join(
            ["- " + lines[0]] + [("  " + line).rstrip() for line in lines[1:]]
        )

    def code(self, text: str) -> str:
        """Inline code, linked to the symbol it names if a page documents it."""
        span = code_span(text)
        url = self.link_for(text)
        return f"[{span}]({url})" if url else span

    def link_for(self, text: str) -> Optional[str]:
        """The URL of the symbol a piece of inline code names, if any."""
        name = text.strip().removesuffix("()")
        if name == PACKAGE or not re.fullmatch(r"[A-Za-z_][\w.]*", name):
            return None
        # A full path, a name on the page, or a dotted path from the package
        # (``pubsub.Topic``); a bare name from elsewhere is too likely to
        # mean something else.
        candidates = [name]
        if self.current is not None:
            candidates.append(f"{self.current.module.path}.{name}")
        if "." in name:
            candidates.append(f"{PACKAGE}.{name}")
        for candidate in candidates:
            if candidate in self.targets:
                return self.targets[candidate]
        return None

    def prose(self, text: str) -> str:
        """Docstring prose as MDX-safe Markdown.

        Indented blocks and literal blocks (a paragraph ending ``::``) become
        fenced code; fenced code is kept as it is. In the rest, reST inline
        literals and roles become inline code, and characters MDX would read
        as JSX or expressions are escaped.
        """
        lines = text.split("\n")
        out: list[str] = []
        i = 0
        while i < len(lines):
            line = lines[i]
            stripped = line.lstrip()
            if stripped.startswith("```"):
                end = i + 1
                while end < len(lines) and not lines[end].lstrip().startswith("```"):
                    end += 1
                out += lines[i : end + 1]
                i = end + 1
                continue
            prev = out[-1] if out else ""
            underline = lines[i + 1].strip() if i + 1 < len(lines) else ""
            if stripped and re.fullmatch(r"([-=~^])\1{2,}", underline):
                # A reST section title: the page's headings are its own.
                out.append(f"**{self.inline(stripped)}**")
                i += 2
                continue
            if indent(line) >= 4 and stripped and not prev.strip() and not in_list(out):
                end = i
                while end < len(lines) and (
                    not lines[end].strip() or indent(lines[end]) >= 4
                ):
                    end += 1
                block = lines[i:end]
                while block and not block[-1].strip():
                    block.pop()
                out.append(fence(dedent(block)))
                out.append("")
                i = i + len(block)
                continue
            out.append(self.inline(line))
            i += 1
        text = "\n".join(out).strip("\n")
        text = re.sub(r"\n{3,}", "\n\n", text)
        # A reST literal block's "::" reads as ":" (or nothing, alone).
        text = re.sub(r"(?m)^\s*::$", "", text)
        text = re.sub(r"(?m)(\S)::$", r"\1:", text)
        return text

    def inline(self, line: str) -> str:
        """A line of prose with its inline code and escapes."""
        out = []
        pos = 0
        pattern = re.compile(
            r"``(?P<literal>.+?)``"
            r"|:(?:[a-z]+:)?[a-z]+:`~?(?P<role>[^`]+)`"
            r"|`(?P<code>[^`]+)`"
            r"|<(?P<url>https?://[^>\s]+)>"
            r"|\[(?P<text>[^\]]+)\]\((?P<href>[^)\s]+)\)"
            r"|\[(?P<ref>[A-Za-z_][\w.]*)\](?![(\[])"
        )
        for match in pattern.finditer(line):
            out.append(escape(line[pos : match.start()]))
            if match["literal"] is not None:
                out.append(self.code(match["literal"]))
            elif match["role"] is not None:
                role = match["role"]
                if match.group(0).split("`")[1].startswith("~"):
                    role = role.rsplit(".", 1)[-1]
                out.append(
                    self.code(role)
                    if role == match["role"]
                    else self.role(match["role"], role)
                )
            elif match["code"] is not None:
                out.append(self.code(match["code"]))
            elif match["ref"] is not None:
                # A reference to a symbol, as mkdocstrings writes one; one
                # to a member with no section of its own links to its owner.
                name = match["ref"]
                url = self.link_for(name)
                if url is None and "." in name:
                    url = self.link_for(name.rsplit(".", 1)[0])
                ref = code_span(name)
                if url is not None:
                    out.append(f"[{ref}]({url})")
                else:
                    out.append(ref if "." in name else escape(match.group(0)))
            elif match["url"] is not None:
                out.append(f"[{escape(match['url'])}]({match['url']})")
            else:
                out.append(f"[{escape(match['text'])}]({match['href']})")
            pos = match.end()
        out.append(escape(line[pos:]))
        return "".join(out)

    def role(self, target: str, shown: str) -> str:
        """A reST role shown by a shorter name than its target."""
        span = code_span(shown)
        url = self.link_for(target)
        return f"[{span}]({url})" if url else span


def lineage(cls: griffe.Class) -> list[griffe.Class]:
    """A class and the classes it inherits from, in resolution order."""
    try:
        return [cls, *cls.mro()]
    except ValueError:
        return [cls]


def class_members(cls: griffe.Class) -> list[Documented]:
    """A class's documented members: its own, then its private bases'.

    A private base's members are documented on the class, since the base
    has no section; a public base's are documented on it.
    """
    attributes_documented = docstring_attributes(cls)
    enum = is_enum(cls)
    seen: set[str] = set()
    members: list[tuple[int, int, Documented]] = []
    for depth, owner in enumerate(lineage(cls)):
        inherited = depth > 0
        for name, member in owner.members.items():
            if name in seen or member.is_alias:
                continue
            seen.add(name)
            if inherited and not owner.name.startswith("_"):
                continue
            if name.startswith("_"):
                if not (name in DOCUMENTED_DUNDERS and member.docstring):
                    continue
            if isinstance(member, griffe.Attribute):
                if enum and not inherited and "property" not in member.labels:
                    continue
                if (
                    "property" not in member.labels
                    and name in attributes_documented
                    and not member.docstring
                ):
                    continue
                if is_type_variable(member):
                    continue
            if isinstance(member, (griffe.Class, griffe.Function, griffe.Attribute)):
                members.append((depth, member.lineno or 0, member))
    # The constructor first, then the rest as their classes have them.
    members.sort(key=lambda m: (m[2].name != "__init__", m[0], m[1]))
    return [m for _, _, m in members]


def docstring_attributes(cls: griffe.Class) -> set[str]:
    """The attributes a class's docstring documents."""
    names: set[str] = set()
    if cls.docstring:
        for section in cls.docstring.parse("google", **PARSER_OPTIONS):
            if isinstance(section, griffe.DocstringSectionAttributes):
                names |= {a.name for a in section.value}
    return names


def enum_members(cls: griffe.Class) -> list[griffe.Attribute]:
    """An enum's members its docstring doesn't document, in source order."""
    if not is_enum(cls):
        return []
    documented = docstring_attributes(cls)
    found = [
        m
        for name, m in cls.members.items()
        if isinstance(m, griffe.Attribute)
        and not name.startswith("_")
        and name not in documented
        and "property" not in m.labels
        and "class-attribute" in m.labels
    ]
    return sorted(found, key=lambda m: m.lineno or 0)


def is_enum(cls: griffe.Class) -> bool:
    """Whether a class is an enum, by its bases' names."""
    return any(
        re.search(r"\b(Enum|IntEnum|StrEnum|Flag|IntFlag)\b", str(base))
        for base in cls.bases
    )


def constructor(cls: griffe.Class) -> Optional[griffe.Function]:
    """The ``__init__`` a class is constructed with, if the package defines one."""
    for owner in lineage(cls):
        init = owner.members.get("__init__")
        if isinstance(init, griffe.Function):
            return init
    return None


# Signatures.


def requote(code: str) -> str:
    """Code with its simple string literals double-quoted, as the source has them.

    griffe writes values and defaults back with single quotes.
    """
    return re.sub(r"'([^'\"\\\n]*)'", r'"\1"', code)


def signature(obj: Documented, name: str) -> str:
    """A symbol's declaration, as Python."""
    if isinstance(obj, griffe.Class):
        bases = ", ".join(str(b) for b in obj.bases)
        head = f"class {name}({bases})" if bases else f"class {name}"
        init = None if is_enum(obj) else constructor(obj)
        if init is not None:
            return f"{head}:\n" + indent_block(
                function_signature(init, "__init__") + ": ..."
            )
        return head
    if isinstance(obj, griffe.Function):
        overloads = obj.overloads or []
        if overloads:
            return "\n\n".join(
                "@overload\n" + function_signature(o, name) for o in overloads
            )
        return function_signature(obj, name)
    cls = assigned_class(obj)
    if cls is not None:
        bases = ", ".join(str(b) for b in cls.bases)
        return f"class {name}({bases})" if bases else f"class {name}"
    return attribute_signature(obj, name)


def function_signature(func: griffe.Function, name: str) -> str:
    """A function's ``def`` line, with its decorators."""
    decorators = []
    for label in ("staticmethod", "classmethod"):
        if label in func.labels:
            decorators.append(f"@{label}")
    prefix = "async def" if "async" in func.labels else "def"
    params = parameters(func)
    returns = f" -> {func.returns}" if func.returns is not None else ""
    one_line = f"{prefix} {name}({', '.join(params)}){returns}"
    if len(one_line) <= LINE_LENGTH or not params:
        sig = one_line
    else:
        body = "".join(f"    {p},\n" for p in params)
        sig = f"{prefix} {name}(\n{body}){returns}"
    return "\n".join([*decorators, sig])


def parameters(func: griffe.Function) -> list[str]:
    """A function's parameters as written, with ``/`` and ``*`` markers."""
    kinds = griffe.ParameterKind
    out: list[str] = []
    seen_keyword_marker = False
    params = list(func.parameters)
    for i, param in enumerate(params):
        if param.kind is kinds.keyword_only and not seen_keyword_marker:
            out.append("*")
            seen_keyword_marker = True
        if param.kind is kinds.var_positional:
            seen_keyword_marker = True
        text = param.name
        if param.kind is kinds.var_positional:
            text = f"*{text}"
        elif param.kind is kinds.var_keyword:
            text = f"**{text}"
        is_self = (
            i == 0
            and param.name in ("self", "cls")
            and func.parent
            and func.parent.is_class
        )
        # griffe gives `*args` and `**kwargs` the empty default they get,
        # which they can't be written with.
        default = (
            None
            if param.kind in (kinds.var_positional, kinds.var_keyword)
            else param.default
        )
        # A dataclass field's `field(default_factory=list)` is a new value
        # for each instance, which griffe writes as the call `list()`; it is
        # written as `inspect.signature` writes it.
        if default is not None and is_factory_field(func, param.name):
            default = "<factory>"
        if param.annotation is not None and not is_self:
            text += f": {param.annotation}"
            if default is not None:
                text += f" = {default}"
        elif default is not None:
            text += f"={default}"
        out.append(text)
        is_last_positional_only = param.kind is kinds.positional_only and (
            i + 1 == len(params) or params[i + 1].kind is not kinds.positional_only
        )
        if is_last_positional_only:
            out.append("/")
    return out


def raw_sections(text: str) -> dict[str, str]:
    """A docstring's Returns and Yields sections, as written."""
    sections = {}
    lines = text.splitlines()
    for i, line in enumerate(lines):
        title = line.strip().removesuffix(":")
        if title not in ("Returns", "Yields") or not line.rstrip().endswith(":"):
            continue
        indent = len(line) - len(line.lstrip())
        body = []
        for next_line in lines[i + 1 :]:
            if next_line.strip() and len(next_line) - len(next_line.lstrip()) <= indent:
                break
            body.append(next_line)
        sections[title] = textwrap.dedent("\n".join(body)).strip()
    return sections


def is_factory_field(func: griffe.Function, name: str) -> bool:
    """Whether a dataclass's ``__init__`` parameter has a ``default_factory``."""
    cls = func.parent
    if func.name != "__init__" or not cls or not cls.is_class:
        return False
    if "dataclass" not in cls.labels:
        return False
    member = cls.members.get(name)
    value = getattr(member, "value", None)
    return value is not None and "default_factory=" in str(value)


def attribute_signature(attr: griffe.Attribute, name: str) -> str:
    """An attribute's declaration, or a property's ``def`` line."""
    if "property" in attr.labels:
        returns = f" -> {attr.annotation}" if attr.annotation is not None else ""
        return f"@property\ndef {name}(self){returns}"
    text = name
    if attr.annotation is not None:
        text += f": {attr.annotation}"
    value = str(attr.value) if attr.value is not None else ""
    if value and "\n" not in value and len(value) <= MAX_VALUE_LENGTH:
        text += f" = {value}"
    return text


# Text helpers.


def module_of(obj: Documented) -> str:
    """The path of the module that defines a symbol."""
    parent = obj.parent
    while parent is not None and not parent.is_module:
        parent = parent.parent
    return parent.path if parent is not None else ""


def first_sentence(text: str) -> str:
    """A docstring's first sentence, on one line."""
    paragraph = text.strip().split("\n\n")[0].replace("\n", " ")
    match = re.match(r"(.+?\.)(\s|$)", paragraph)
    return match.group(1) if match else paragraph


def escape(text: str) -> str:
    """Prose with what MDX reads as JSX or expressions escaped."""
    return (
        text.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace("{", "\\{")
        .replace("}", "\\}")
    )


def code_span(text: str) -> str:
    """Inline code for a piece of text, however many backticks it holds."""
    runs = re.findall(r"`+", text)
    ticks = "`" * (max((len(r) for r in runs), default=0) + 1)
    if runs or text.startswith(" ") or text.endswith(" "):
        return f"{ticks} {text} {ticks}"
    return f"{ticks}{text}{ticks}"


def fence(code: str, language: str = "python") -> str:
    """A fenced code block."""
    code = code.strip("\n")
    first = code.lstrip().split("\n", 1)[0]
    if language == "python" and re.match(r"(\$ |encore |uv |pip |npm |curl )", first):
        language = "sh"
    elif language == "python" and re.match(r"[{\[]\s*(\"|$)", first):
        language = "json"
    runs = re.findall(r"^\s*(`{3,})", code, flags=re.MULTILINE)
    ticks = "`" * max([3, *(len(r) + 1 for r in runs)])
    return f"{ticks}{language}\n{code}\n{ticks}"


def indent(line: str) -> int:
    """A line's indentation."""
    return len(line) - len(line.lstrip(" "))


def dedent(lines: list[str]) -> str:
    """Lines with their common indentation removed."""
    width = min(indent(line) for line in lines if line.strip())
    return "\n".join(line[width:] for line in lines)


def indent_block(text: str) -> str:
    """Text indented one level."""
    return "\n".join(f"    {line}" if line else line for line in text.split("\n"))


def in_list(lines: list[str]) -> bool:
    """Whether the paragraph before a blank line is a list item's."""
    for line in reversed(lines[:-1] if lines and not lines[-1].strip() else lines):
        if not line.strip():
            return False
        if re.match(r"\s*([-*+]|\d+[.)])\s", line):
            return True
    return False


if __name__ == "__main__":
    sys.exit(main())
