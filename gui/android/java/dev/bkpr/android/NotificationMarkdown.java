package dev.bkpr.android;

import org.commonmark.ext.gfm.strikethrough.Strikethrough;
import org.commonmark.ext.gfm.strikethrough.StrikethroughExtension;
import org.commonmark.node.AbstractVisitor;
import org.commonmark.node.Code;
import org.commonmark.node.CustomNode;
import org.commonmark.node.Emphasis;
import org.commonmark.node.HtmlInline;
import org.commonmark.node.Image;
import org.commonmark.node.Link;
import org.commonmark.node.Node;
import org.commonmark.node.SourceSpan;
import org.commonmark.node.StrongEmphasis;
import org.commonmark.node.Text;
import org.commonmark.parser.IncludeSourceSpans;
import org.commonmark.parser.Parser;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Deque;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Readable one-paragraph projection of a chat body for the notification shade.
 *
 * <p>The host flattens line breaks and may cut the body anywhere, so block structure is gone
 * before Android sees it. CommonMark parses the inline syntax; leftover block markers are
 * recognized only where they stand alone. Nothing here opens links or loads images.
 */
final class NotificationMarkdown {
    enum Style { BOLD, ITALIC, MONOSPACE }

    /** One styled UTF-16 range of the visible text. */
    static final class Span {
        final int start;
        final int end;
        final Style style;

        Span(int start, int end, Style style) {
            this.start = start;
            this.end = end;
            this.style = style;
        }
    }

    /** Sanitized visible text and its styles; the text alone is always readable. */
    static final class Preview {
        final String text;
        final List<Span> spans;

        Preview(String text, List<Span> spans) {
            this.text = text;
            this.spans = Collections.unmodifiableList(spans);
        }
    }

    private static final Parser PARSER = Parser.builder()
            .extensions(Collections.singleton(StrikethroughExtension.builder().requireTwoTildes(true).build()))
            .enabledBlockTypes(Collections.emptySet())
            .includeSourceSpans(IncludeSourceSpans.BLOCKS_AND_INLINES)
            .build();
    private static final String FENCE = "```";
    /** Replaces a destination cut before its end; it is never shown or opened. */
    private static final String LINK_END = "](#)";
    private static final Pattern CUT_DESTINATION = Pattern.compile("\\]\\((?:[^()]|\\([^()]*\\)?)*+$");
    private static final Pattern CUT_IMAGE = Pattern.compile("!\\[[^\\]]*+$");
    private static final Pattern CUT_AUTOLINK = Pattern.compile("<((?:https?|mailto):[^\\s`]*+)$");
    private static final Pattern DANGLING_OPENER = Pattern.compile("\\s*(?:(?<!\\S)[*_~`]+)?\\s*$");
    private static final Pattern LEADING_BLOCK = Pattern.compile("^(?:(?:>|#{1,6}|-{3,}|\\*{3,}|_{3,})\\s+)++");
    private static final Pattern MARKER = Pattern.compile("(?<!\\S)(?:(?<heading>#{2,6})"
            + "|[-*+]\\s+\\[(?<task>[ xX])\\]|(?<rule>-{3,}|\\*{3,}|_{3,})|(?<bullet>\\*)"
            + "|(?:>\\s+)?\\[!(?<alert>NOTE|TIP|IMPORTANT|WARNING|CAUTION)\\](?:\\s+>)?)(?!\\S)");
    private static final Pattern TABLE_RULE = Pattern.compile("\\|(?:\\s*:?-+:?\\s*\\|)++");
    private static final Pattern TABLE_ROW = Pattern.compile("\\|\\s*\\|");
    /** A flattened multi-line fence keeps a space before its closing run; inline code need not. */
    private static final Pattern FENCE_WITH_INFO = Pattern.compile("(`{3,})([^\\s`]+)\\s+(\\S.*)\\s\\1");
    /** Common info words; any other first word stays visible, since it may be the command itself. */
    private static final Set<String> LANGUAGES = new HashSet<>(Arrays.asList("bash", "c", "console", "cpp",
            "cs", "csharp", "css", "csv", "diff", "dockerfile", "fish", "go", "graphql", "groovy", "html",
            "ini", "java", "javascript", "js", "json", "json5", "jsonc", "jsx", "kotlin", "kt", "log", "lua",
            "makefile", "markdown", "md", "mermaid", "nix", "patch", "php", "plaintext", "powershell",
            "proto", "py", "python", "rb", "rs", "ruby", "rust", "scss", "sh", "shell", "slint", "sql",
            "svg", "swift", "text", "toml", "ts", "tsx", "txt", "typescript", "xml", "yaml", "yml", "zig",
            "zsh"));
    private static final Pattern HTML_TAG = Pattern.compile("^<(/?)([A-Za-z][A-Za-z0-9]*)");
    /** Lowercase only, so generic parameters such as {@code Vec<U>} stay visible. */
    private static final Set<String> INLINE_TAGS = new HashSet<>(Arrays.asList("a", "b", "code", "del", "em",
            "i", "ins", "kbd", "mark", "s", "small", "span", "strong", "sub", "sup", "u"));
    private static final Set<String> BREAKING_TAGS = new HashSet<>(Arrays.asList("blockquote", "details",
            "div", "h1", "h2", "h3", "h4", "h5", "h6", "li", "ol", "p", "pre", "summary", "table",
            "tbody", "td", "th", "thead", "tr", "ul"));
    /**
     * Closers for syntax cut open by truncation; code binds before emphasis. A lone {@code *} or
     * {@code _} is as likely a glob or an identifier, so it stays literal.
     */
    private static final String[] CLOSERS = { FENCE, "`", LINK_END, "**", "__", "~~" };
    /** Real bodies nest a few styles; hostile ones must not buy a parse per delimiter. */
    private static final int MAX_CLOSED = 8;

    static Preview project(String raw, int maxCodePoints) {
        String source = PushPayload.sanitize(raw, Integer.MAX_VALUE);
        Renderer rendered = render(closeOpenSyntax(source));
        String text = rendered.out.toString();
        // A body made only of syntax is more useful shown literally than as an empty alert.
        if (text.isEmpty() || text.equals("…")) {
            return new Preview(PushPayload.truncateCodePoints(source, maxCodePoints), Collections.emptyList());
        }
        String visible = PushPayload.truncateCodePoints(text, maxCodePoints);
        int styledEnd = visible.length() < text.length() ? visible.length() - 1 : visible.length();
        List<Span> spans = new ArrayList<>();
        for (Span span : rendered.spans) {
            int end = Math.min(span.end, styledEnd);
            if (span.start < end) spans.add(new Span(span.start, end, span.style));
        }
        return new Preview(visible, spans);
    }

    private static Renderer render(String source) {
        String body = LEADING_BLOCK.matcher(source).replaceFirst("");
        int fullLength = body.length();
        boolean rows = false;
        Matcher rule = TABLE_RULE.matcher(body);
        if (rule.find()) {
            Syntax syntax = new Syntax(PARSER.parse(body));
            StringBuilder kept = new StringBuilder();
            int columns = 0;
            int copied = 0;
            do {
                if (syntax.inCode(rule.start())) continue;
                if (columns == 0) columns = pipes(rule.group()) - 1;
                kept.append(body, copied, rule.start());
                copied = rule.end();
                if (copied < body.length() && body.charAt(copied) == ' ') copied++;
            } while (rule.find());
            if (columns > 0) {
                body = kept.append(body, copied, body.length()).toString().trim();
                if (body.startsWith("|")) body = body.substring(1).trim();
                if (body.endsWith("|")) body = body.substring(0, body.length() - 1).trim();
                rows = hasFullRows(body, columns);
            }
        }
        Node document = PARSER.parse(body);
        Renderer renderer = new Renderer(body, rows, body.startsWith("* "), new Syntax(document).pairedTags);
        renderer.hidden = fullLength - body.length();
        document.accept(renderer);
        return renderer;
    }

    /** Whether every {@code | |} can only be a row break; an empty cell flattens to the same text. */
    private static boolean hasFullRows(String table, int columns) {
        String[] rows = TABLE_ROW.split(table);
        for (int row = 0; row < rows.length - 1; row++) {
            int cells = pipes(rows[row]) + 1;
            // Prose before the header may add pipes, and the last row may be cut.
            if (row == 0 ? cells < columns : cells != columns) return false;
        }
        return true;
    }

    private static int pipes(String text) {
        return (int) text.chars().filter(character -> character == '|').count();
    }

    /** Close an unterminated fence, and any syntax the host's trailing ellipsis cut open. */
    private static String closeOpenSyntax(String source) {
        boolean cut = source.endsWith("…");
        String tail = cut ? "…" : "";
        String body = source.substring(0, source.length() - tail.length());
        if (cut) {
            body = DANGLING_OPENER.matcher(body).replaceFirst("");
        }
        int length = render(body + tail).sourceLength();
        int closed = 0;
        for (int index = 0; index < CLOSERS.length && closed < MAX_CLOSED; ) {
            String closer = CLOSERS[index];
            if (mayBeOpen(body, closer, cut)) {
                Matcher destination = CUT_DESTINATION.matcher(body);
                String candidate = closer.equals(LINK_END) && destination.find()
                        ? destination.replaceFirst(LINK_END)
                        : body + (closer.equals(FENCE) ? " " : "") + closer;
                Renderer rendered = render(candidate + tail);
                int visible = rendered.sourceLength();
                // An unmatched closer stays visible and lengthens the text; a match hides its opener.
                if (visible < length && !(closer.equals(LINK_END) && rendered.out.toString().contains(LINK_END))) {
                    body = candidate;
                    length = visible;
                    closed++;
                    index = 0;
                    continue;
                }
            }
            index++;
        }
        if (cut) body = CUT_AUTOLINK.matcher(body).replaceFirst("$1");
        return body + tail;
    }

    private static boolean mayBeOpen(String body, String closer, boolean cut) {
        if (closer.equals(LINK_END)) {
            return cut && (CUT_DESTINATION.matcher(body).find() || CUT_IMAGE.matcher(body).find());
        }
        int opener = body.lastIndexOf(closer);
        if (opener < 0) return false;
        int next = opener + closer.length();
        switch (closer) {
            // Elsewhere in an uncut body, a lone fence is more likely being mentioned than left open.
            case FENCE: return cut || opener == 0;
            // Emphasis starts on a word, code or link. Before other symbols it must also start a
            // word itself: **/*.md is a glob and __("text") is a call.
            case "**": case "__": case "~~":
                if (!cut || next == body.length()) return false;
                if (Character.isLetterOrDigit(body.codePointAt(next)) || "`[*_".indexOf(body.charAt(next)) >= 0) {
                    return true;
                }
                return !closer.equals("__") && " /.".indexOf(body.charAt(next)) < 0
                        && (opener == 0 || body.charAt(opener - 1) == ' ');
            default: return cut;
        }
    }

    /** Code ranges and matched HTML tags, which decide whether lookalike syntax is content. */
    private static final class Syntax extends AbstractVisitor {
        final Set<Node> pairedTags = new HashSet<>();
        private final List<SourceSpan> code = new ArrayList<>();
        private final Map<String, Deque<Node>> openTags = new HashMap<>();

        Syntax(Node document) { document.accept(this); }

        boolean inCode(int index) {
            for (SourceSpan span : code) {
                if (index >= span.getInputIndex() && index < span.getInputIndex() + span.getLength()) return true;
            }
            return false;
        }

        @Override public void visit(Code node) { code.addAll(node.getSourceSpans()); }

        @Override public void visit(HtmlInline node) {
            Matcher tag = HTML_TAG.matcher(node.getLiteral());
            if (!tag.find()) return;
            Deque<Node> open = openTags.computeIfAbsent(tag.group(2), name -> new ArrayDeque<>());
            if (tag.group(1).isEmpty()) {
                open.push(node);
            } else if (!open.isEmpty()) {
                pairedTags.add(open.pop());
                pairedTags.add(node);
            }
        }
    }

    private static final class Renderer extends AbstractVisitor {
        final PushPayload.DisplayText out = new PushPayload.DisplayText();
        final List<Span> spans = new ArrayList<>();
        private final String source;
        private final boolean rows;
        private final boolean starList;
        private final Set<Node> pairedTags;
        /** Source characters dropped by the table projection. */
        private int hidden;
        private int labelLength;

        Renderer(String source, boolean rows, boolean starList, Set<Node> pairedTags) {
            this.source = source;
            this.rows = rows;
            this.starList = starList;
            this.pairedTags = pairedTags;
        }

        @Override public void visit(Text node) {
            String prose = node.getLiteral();
            if (rows) {
                prose = TABLE_ROW.matcher(prose).replaceAll("·");
                hidden += node.getLiteral().length() - prose.length();
            }
            // Let the lookbehind see what precedes this node, so `a`- is not a list marker.
            String before = out.lastCharacter();
            String text = before + prose;
            Matcher marker = MARKER.matcher(text).region(before.length(), text.length())
                    .useTransparentBounds(true);
            int copied = before.length();
            while (marker.find()) {
                // Styled text follows directly: -**5** is a value, not a list item.
                if (marker.end() == text.length() && node.getNext() != null) break;
                out.append(text.substring(copied, marker.start()));
                out.append(replacement(marker));
                copied = marker.end();
            }
            out.append(text.substring(copied));
        }

        private String replacement(Matcher marker) {
            if (marker.group("heading") != null) return "";
            if (marker.group("rule") != null) return "—";
            if (marker.group("task") != null) return marker.group("task").equals(" ") ? "☐" : "☑";
            if (marker.group("alert") != null) {
                return marker.group("alert").charAt(0) + marker.group("alert").substring(1).toLowerCase(Locale.ROOT) + ":";
            }
            return starList ? "•" : "*";
        }

        @Override public void visit(Code node) {
            SourceSpan span = node.getSourceSpans().get(0);
            Matcher fence = FENCE_WITH_INFO.matcher(
                    source.substring(span.getInputIndex(), span.getInputIndex() + span.getLength()));
            boolean hasInfo = fence.matches() && LANGUAGES.contains(fence.group(2).toLowerCase(Locale.ROOT));
            String literal = hasInfo ? fence.group(3) : node.getLiteral();
            int from = out.length();
            out.append(literal);
            style(from, Style.MONOSPACE);
        }

        @Override public void visit(StrongEmphasis node) { styled(node, Style.BOLD); }

        @Override public void visit(Emphasis node) { styled(node, Style.ITALIC); }

        @Override public void visit(CustomNode node) {
            // Expanded alerts drop strikethrough spans, which would present retracted text as current.
            boolean struck = node instanceof Strikethrough;
            if (struck) label("[struck: ");
            visitChildren(node);
            if (struck) label("]");
        }

        @Override public void visit(Link node) {
            int from = out.length();
            visitChildren(node);
            if (out.length() == from) out.append(node.getDestination());
        }

        @Override public void visit(Image node) {
            Renderer alt = new Renderer(source, false, false, pairedTags);
            alt.visitChildren(node);
            label(alt.out.length() == 0 ? "[image" : "[image: ");
            out.append(alt.out.toString());
            label("]");
        }

        @Override public void visit(HtmlInline node) {
            String literal = node.getLiteral();
            if (literal.startsWith("<!--")) return;
            Matcher tag = HTML_TAG.matcher(literal);
            String name = tag.find() ? tag.group(2) : "";
            if (name.equals("img")) label("[image]");
            else if (name.equals("br") || name.equals("hr")) out.append(" ");
            // An unpaired tag is more likely a placeholder such as <a> than markup.
            else if (!pairedTags.contains(node)) out.append(literal);
            else if (BREAKING_TAGS.contains(name)) out.append(" ");
            else if (!INLINE_TAGS.contains(name)) out.append(literal);
        }

        /** Append placeholder text that has no counterpart in the source. */
        private void label(String text) {
            out.append(text);
            labelLength += text.length();
        }

        /** Visible length with placeholders and table projection undone, so parses are comparable. */
        int sourceLength() { return out.length() - labelLength + hidden; }

        private void styled(Node node, Style style) {
            int from = out.length();
            visitChildren(node);
            style(from, style);
        }

        private void style(int from, Style style) {
            int end = out.length();
            if (from < end && out.charAt(from) == ' ') from++;
            if (from < end) spans.add(new Span(from, end, style));
        }
    }

    private NotificationMarkdown() {}
}
