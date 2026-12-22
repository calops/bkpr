package dev.bkpr.android;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/** Deterministic JVM tests for the readable projection of flattened Markdown bodies. */
public final class NotificationMarkdownTest {
    private static final int LIMIT = 512;

    /** Expect exact visible text, then each styled run as {@code STYLE:run}. */
    private static void expect(String markdown, String text, String... styles) {
        NotificationMarkdown.Preview preview = NotificationMarkdown.project(markdown, LIMIT);
        List<String> actual = new ArrayList<>();
        for (NotificationMarkdown.Span span : preview.spans) {
            actual.add(span.style + ":" + preview.text.substring(span.start, span.end));
        }
        List<String> expected = new ArrayList<>(java.util.Arrays.asList(styles));
        Collections.sort(actual);
        Collections.sort(expected);
        if (!preview.text.equals(text) || !actual.equals(expected)) {
            throw new AssertionError(markdown + "\n expected " + text + " " + expected
                    + "\n   actual " + preview.text + " " + actual);
        }
    }

    private static void inlineStyles() {
        expect("Plain text, 2 * 3 * 4 and snake_case_name", "Plain text, 2 * 3 * 4 and snake_case_name");
        expect("**Done**: *all* `cargo test` ~~failed~~ passed", "Done: all cargo test [struck: failed] passed",
                "BOLD:Done", "ITALIC:all", "MONOSPACE:cargo test");
        expect("~~**old** plan~~ ~~gone…", "[struck: old plan] [struck: gone]…", "BOLD:old");
        expect("a ***both*** b", "a both b", "BOLD:both", "ITALIC:both");
        expect("**界隈 `é😀`** ok", "界隈 é😀 ok", "BOLD:界隈 é😀", "MONOSPACE:é😀");
        expect("keep \\*stars\\* and `**code**` &amp; &lt;b&gt;", "keep *stars* and **code** & <b>",
                "MONOSPACE:**code**");
        expect("**open and `tick", "**open and `tick");
    }

    private static void flattenedBlocks() {
        expect("## **Summary** Fixed it. ## Next steps Ship", "Summary Fixed it. Next steps Ship",
                "BOLD:Summary");
        expect("# Title rest", "Title rest");
        expect("#331 and C# are not headings", "#331 and C# are not headings");
        expect("Built. > [!WARNING] > Not merged, 3 > 2", "Built. Warning: Not merged, 3 > 2");
        expect("> [!NOTE] > Merged", "Note: Merged");
        expect("> quoted *words*", "quoted words", "ITALIC:words");
        expect("- one - two - **three**", "- one - two - three", "BOLD:three");
        // A flattened separator and a prose dash look alike, so dashes are never promoted to items.
        expect("- Timeout - raised to 30s", "- Timeout - raised to 30s");
        expect("* delta -**5** ##`x` ok", "• delta -5 ##x ok", "BOLD:5", "MONOSPACE:x");
        expect("* one * two", "• one • two");
        expect("Range 1 - 2 stays", "Range 1 - 2 stays");
        expect("Todo: - [x] built - [ ] shipped", "Todo: ☑ built ☐ shipped");
        expect("1. first 2. second", "1. first 2. second");
        expect("before --- after", "before — after");
        expect("| Name | State | |---|:---:| | `a` | ok | | b | bad |", "Name | State · a | ok · b | bad",
                "MONOSPACE:a");
        // An empty cell and a flattened row break look alike; keep the pipes when rows do not add up.
        expect("| a | | b | |---|---|---| | 1 | | 3 |", "a | | b | | 1 | | 3");
        // Table syntax inside code is content.
        expect("Use `|---|` as the separator", "Use |---| as the separator", "MONOSPACE:|---|");
        expect("| a | b | |---|---| | `|-|` | c |", "a | b · |-| | c", "MONOSPACE:|-|");
        expect("``` | a | |---| | 1…", "| a | |---| | 1…", "MONOSPACE:| a | |---| | 1");
    }

    private static void fences() {
        expect("Run ```sh cargo test --all ``` now", "Run cargo test --all now", "MONOSPACE:cargo test --all");
        expect("``` ls ## all ```", "ls ## all", "MONOSPACE:ls ## all");
        expect("Use ```a b``` inline", "Use a b inline", "MONOSPACE:a b");
        expect("Use ``` to open a fence", "Use ``` to open a fence");
        expect("Use ```rust to start one", "Use ```rust to start one");
        // Only a language name is dropped; anything else may be the command itself.
        expect("foo ```cargo test ```", "foo cargo test", "MONOSPACE:cargo test");
        expect("```sh cargo test", "cargo test", "MONOSPACE:cargo test");
    }

    private static void linksAndImages() {
        expect("See [the **PR**](https://example.org/1?a=(b)) now", "See the PR now", "BOLD:PR");
        expect("<https://example.org/x> or https://example.org/y",
                "https://example.org/x or https://example.org/y");
        expect("[](https://example.org)", "https://example.org");
        expect("![Shade `shot`](attachment:abc) and ![](https://example.org/x.png)",
                "[image: Shade shot] and [image]");
        expect("[![build](b.svg)](https://ci.example)", "[image: build]");
        expect("See [File 1]", "See [File 1]");
    }

    private static void inertMarkup() {
        expect("a<br>b <b>bold</b> <!-- hidden --> <script>x</script>", "a b bold <script>x</script>");
        expect("Set <a> to <p> or </b>", "Set <a> to <p> or </b>");
        expect("Replace <b> in `x </b>` now", "Replace <b> in x </b> now", "MONOSPACE:x </b>");
        expect("The </b> closes; <blockquote>x</blockquote>", "The </b> closes; x");
        expect("</i> then <i>x</i>", "</i> then x");
        expect("Vec<String> or Vec<U> stays", "Vec<String> or Vec<U> stays");
        // Entities decode after the first sanitization pass, so they need their own.
        expect("a&#x202e;b&#27;[31mc&#10;&#8232;&nbsp;d&zwj;", "ab[31mc d");
        expect("`x\u202ey`", "xy", "MONOSPACE:xy");
    }

    private static void truncatedSource() {
        expect("Fix **bold and `code te…", "Fix bold and code te…", "BOLD:bold and code te", "MONOSPACE:code te");
        expect("Fix **bold**…", "Fix bold…", "BOLD:bold");
        expect("Fix **…", "Fix…");
        expect("Use *italic*…", "Use italic…", "ITALIC:italic");
        expect("cp a* b* …", "cp a* b*…");
        expect("Code ``a ` b``…", "Code a ` b…", "MONOSPACE:a ` b");
        expect("Escaped \\*…", "Escaped *…");
        expect("Run ```rust fn main() {…", "Run fn main() {…", "MONOSPACE:fn main() {");
        expect("See [docs](https://exam…", "See docs…");
        expect("See [d](https://x.y/Foo_(bar…", "See d…");
        expect("See [d](https://x.y \"tit…", "See d…");
        expect("Compare a](b and `f[0](x…", "Compare a](b and f[0](x…", "MONOSPACE:f[0](x");
        expect("See ![x](a…", "See [image: x]…");
        expect("See ![Sha…", "See [image: Sha]…");
        expect("See ![…", "See [image]…");
        expect("Visit <https://exam…", "Visit https://exam…");
        expect("Visit `<https://exam…", "Visit <https://exam…", "MONOSPACE:<https://exam");
        // An open bracket alone is as likely an index or a list as a link label.
        expect("x = [1, 2…", "x = [1, 2…");
        expect("Fix **✅ done te…", "Fix ✅ done te…", "BOLD:✅ done te");
        expect("Fix **#331 te…", "Fix #331 te…", "BOLD:#331 te");
        expect("Fix **(see te…", "Fix (see te…", "BOLD:(see te");
        expect("Call __(\"text…", "Call __(\"text…");
        expect("All *.rs files and _private te…", "All *.rs files and _private te…");
        expect("All **/x and 3 * 4*5 te…", "All **/x and 3 * 4*5 te…");
        expect("Call foo(bar and 2 * 3…", "Call foo(bar and 2 * 3…");
    }

    private static void neverEmpty() {
        expect("[note]: done", "[note]: done");
        expect("---", "—");
        expect("<!-- x -->", "<!-- x -->");
        expect("**", "**");
        expect("&nbsp;", "&nbsp;");
        expect("", "");
    }

    private static void bounds() {
        NotificationMarkdown.Preview cut = NotificationMarkdown.project("ab **" + repeat("😀", 20) + "** `z`", 10);
        if (!cut.text.equals("ab " + repeat("😀", 6) + "…") || cut.spans.size() != 1
                || cut.spans.get(0).end != cut.text.length() - 1) {
            throw new AssertionError("bounded preview: " + cut.text);
        }
        for (String hostile : new String[] { "*a **a ", "[", "![", "`", "```", "<", "> ", "_a", "](", "|-|", "&#" }) {
            NotificationMarkdown.Preview preview = NotificationMarkdown.project(repeat(hostile, 3000 / hostile.length()) + "…", LIMIT);
            if (preview.text.isEmpty() || preview.text.codePointCount(0, preview.text.length()) > LIMIT) {
                throw new AssertionError("hostile input: " + hostile);
            }
            for (NotificationMarkdown.Span span : preview.spans) {
                if (span.start < 0 || span.start >= span.end || span.end > preview.text.length()) {
                    throw new AssertionError("span range: " + hostile);
                }
            }
        }
    }

    private static String repeat(String value, int count) {
        return String.join("", Collections.nCopies(count, value));
    }

    public static void main(String[] args) {
        inlineStyles();
        flattenedBlocks();
        fences();
        linksAndImages();
        inertMarkup();
        truncatedSource();
        neverEmpty();
        bounds();
        System.out.println("NotificationMarkdownTest: ok");
    }
}
