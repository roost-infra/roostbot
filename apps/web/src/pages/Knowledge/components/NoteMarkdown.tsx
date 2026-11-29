/**
 * One note's markdown, rendered.
 *
 * The stack is the one already in the bundle (`react-markdown` + gfm + math +
 * KaTeX + the chat's highlighter and mermaid renderer), so a note looks like the
 * same text in the conversation. Two things are this page's own: wiki links,
 * rewritten by `utils/wikilink.ts`, and wiki-link images, which resolve against
 * the vault and are fetched with the account's token.
 *
 * Not the chat's `Markdown`: that renderer is a message surface — streaming
 * repair, citation bubbles, file-link routing through the chat's workspace and
 * link-action contexts — none of which a stored note has, and half of which
 * needs a context the vault page is not inside.
 */
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import ReactMarkdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import remarkMath from 'remark-math';
import rehypeKatex from 'rehype-katex';
import { Check, Copy } from 'lucide-react';
import 'katex/dist/katex.min.css';

import { useTheme } from '@/contexts/ThemeContext';
import { copyText } from '@/lib/clipboard';
import SyntaxHighlighter, { oneDark, oneLight } from '@/pages/ChatAgent/components/SyntaxHighlighter';
import MermaidDiagram from '@/pages/ChatAgent/components/markdown/MermaidDiagram';
import NoteImage from './NoteImage';
import remarkWikiLinks from '../utils/wikilink';

/** How long a code block's Copy reads Copied before it turns back. */
const COPIED_MS = 1500;

function NoteCodeBlock({ code, language }: { code: string; language: string | null }) {
  const { t } = useTranslation();
  const { theme } = useTheme();
  const [copied, setCopied] = useState(false);

  if (language === 'mermaid') {
    return <MermaidDiagram code={code} theme={theme} fallback={<pre className="knowledge-code-plain">{code}</pre>} />;
  }

  return (
    <div className="knowledge-code">
      <button
        type="button"
        className="knowledge-code-copy tap-target"
        aria-label={t('knowledge.note.copyCode')}
        onClick={() => {
          void copyText(code).then(() => {
            setCopied(true);
            setTimeout(() => setCopied(false), COPIED_MS);
          }).catch(() => undefined);
        }}
      >
        {copied ? <Check size={12} /> : <Copy size={12} />}
      </button>
      <SyntaxHighlighter
        language={language ?? 'text'}
        style={theme === 'light' ? oneLight : oneDark}
        customStyle={{ margin: 0, padding: '12px 14px', backgroundColor: 'transparent', fontSize: '0.8125rem' }}
        codeTagProps={{ style: { fontFamily: 'inherit' } }}
      >
        {code}
      </SyntaxHighlighter>
    </div>
  );
}

export default function NoteMarkdown({ notePath, content }: { notePath: string; content: string }) {
  // The attacher, not its result: `remarkPlugins` entries are plugins, and a
  // called factory would itself be run as one (with no tree).
  const remarkPlugins = useMemo(() => [remarkGfm, remarkMath, remarkWikiLinks], []);

  const components = useMemo<Components>(
    () => ({
      // A wiki link is the app's own address; an ordinary link leaves the app.
      a: ({ href, children }) =>
        href?.startsWith('/knowledge') ? (
          <Link to={href}>{children}</Link>
        ) : (
          <a href={href} target="_blank" rel="noreferrer noopener">
            {children}
          </a>
        ),
      // `<pre>` is dropped: a fenced block is drawn by the code renderer below,
      // which supplies its own frame (highlighting, copy, mermaid).
      pre: ({ children }) => <>{children}</>,
      code: ({ className, children }) => {
        const text = String(children).replace(/\n$/, '');
        const language = /language-([\w-]+)/.exec(className ?? '')?.[1] ?? null;
        if (className?.startsWith('language-')) {
          return <NoteCodeBlock code={text} language={language} />;
        }
        return <code className="knowledge-inline-code">{children}</code>;
      },
      img: ({ src, alt }) =>
        typeof src === 'string' && src ? (
          <NoteImage src={src} alt={alt} notePath={notePath} />
        ) : null,
    }),
    [notePath],
  );

  return (
    <div className="knowledge-markdown">
      <ReactMarkdown
        remarkPlugins={remarkPlugins}
        rehypePlugins={[rehypeKatex]}
        components={components}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
}
