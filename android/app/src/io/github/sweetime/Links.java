package io.github.sweetime;

import java.util.ArrayList;
import java.util.List;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** Finds the web links in copied text, such as the URL in a share message. */
final class Links {
    private Links() {}

    /** At most this many links are offered for one clip. */
    static final int MAX_LINKS = 3;

    /** http(s) URLs: ASCII URL characters up to a space or other text. */
    private static final Pattern URL = Pattern.compile(
            "https?://[A-Za-z0-9\\-._~:/?#\\[\\]@!$&'()*+,;=%]+",
            Pattern.CASE_INSENSITIVE);

    /**
     * The distinct links in {@code text}, in order, or none when the text is
     * nothing but one link (pasting it whole already gives the link).
     */
    static List<String> in(String text) {
        List<String> links = new ArrayList<>();
        if (text == null) return links;
        Matcher m = URL.matcher(text);
        while (m.find() && links.size() < MAX_LINKS) {
            String link = trim(m.group());
            // A bare scheme such as "https://" is no link.
            if (link.indexOf("://") + 3 < link.length() && !links.contains(link)) links.add(link);
        }
        if (links.size() == 1 && links.get(0).equals(text.trim())) links.clear();
        return links;
    }

    /**
     * Drops what a sentence adds after a link: closing punctuation, and
     * a closing bracket whose opening one is not part of the link.
     */
    static String trim(String link) {
        int end = link.length();
        while (end > 0) {
            char c = link.charAt(end - 1);
            if (".,;:!?'*".indexOf(c) >= 0) {
                end--;
            } else if (c == ')' && unbalanced(link, end, '(', ')')
                    || c == ']' && unbalanced(link, end, '[', ']')) {
                end--;
            } else {
                break;
            }
        }
        return link.substring(0, end);
    }

    private static boolean unbalanced(String link, int end, char open, char close) {
        int depth = 0;
        for (int i = 0; i < end; i++) {
            char c = link.charAt(i);
            if (c == open) depth++;
            else if (c == close) depth--;
        }
        return depth < 0;
    }

    /** A short form for a chip: the link without its scheme and "www.". */
    static String label(String link) {
        String s = link.replaceFirst("(?i)^https?://", "");
        return s.regionMatches(true, 0, "www.", 0, 4) ? s.substring(4) : s;
    }
}
