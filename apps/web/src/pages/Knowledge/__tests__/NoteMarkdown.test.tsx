// @vitest-environment jsdom
/**
 * The note renderer's boundaries: block code keeps its whitespace, raw HTML from
 * a note never becomes markup, and an outbound link opens without handing the
 * new page `window.opener`.
 */
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import { ThemeProvider } from '@/contexts/ThemeContext';

const image = vi.hoisted(() => vi.fn());

vi.mock('../components/NoteImage', () => ({
  default: (props: { src: string; alt?: string; notePath: string }) => {
    image(props);
    return <span data-testid="note-image" data-src={props.src} />;
  },
}));

vi.mock('@/pages/ChatAgent/components/SyntaxHighlighter', () => ({
  default: ({ children }: { children: string }) => (
    <pre data-testid="highlighted">{children}</pre>
  ),
  oneDark: {},
  oneLight: {},
}));

const { default: NoteMarkdown } = await import('../components/NoteMarkdown');

beforeAll(async () => {
  await initI18n({ 'en-US': { translation: enUS }, 'zh-CN': { translation: zhCN } });
  await i18n.changeLanguage('en-US');
});

afterEach(() => {
  cleanup();
  image.mockReset();
});

function draw(content: string) {
  return render(
    <MemoryRouter>
      <ThemeProvider>
        <NoteMarkdown notePath="entities/a.md" content={content} />
      </ThemeProvider>
    </MemoryRouter>,
  );
}

describe('NoteMarkdown', () => {
  it('keeps a whitespace-preserving <pre> around an unlabelled fence', () => {
    const { container } = draw('```\nline one\n  indented\n```');
    const pre = container.querySelector('pre.knowledge-code-plain');
    expect(pre).toBeInTheDocument();
    expect(pre?.textContent).toContain('line one');
    expect(pre?.textContent).toContain('  indented');
  });

  it('keeps a <pre> around an indented code block too', () => {
    const { container } = draw('    indented code\n    second line');
    expect(container.querySelector('pre.knowledge-code-plain')?.textContent).toContain('indented code');
  });

  it('hands a labelled fence to the highlighter exactly once', () => {
    const { container } = draw('```js\nconst x = 1;\n```');
    expect(screen.getByTestId('highlighted')).toHaveTextContent('const x = 1;');
    expect(container.querySelectorAll('pre')).toHaveLength(1);
  });

  it('does not render raw HTML from a note', () => {
    const { container } = draw('<script>alert(1)</script>\n\n<img src=x onerror="alert(2)">');
    expect(container.querySelector('script')).toBeNull();
    expect(container.querySelector('img')).toBeNull();
  });

  it('opens an ordinary link in a new tab without opener', () => {
    draw('[docs](https://example.com/x)');
    const link = screen.getByRole('link', { name: 'docs' });
    expect(link).toHaveAttribute('target', '_blank');
    expect(link.getAttribute('rel')).toContain('noopener');
    expect(link.getAttribute('rel')).toContain('noreferrer');
  });

  it('drops a javascript: link target', () => {
    const { container } = draw('[bad](javascript:alert(1))');
    const link = container.querySelector('a');
    expect(link).toHaveTextContent('bad');
    expect(link?.getAttribute('href') ?? '').not.toContain('javascript:');
  });

  it('passes a root-relative markdown image to the vault image resolver', () => {
    draw('![](/assets/chart.png)');
    expect(screen.getByTestId('note-image')).toHaveAttribute('data-src', '/assets/chart.png');
    expect(image).toHaveBeenCalledWith(
      expect.objectContaining({ src: '/assets/chart.png', notePath: 'entities/a.md' }),
    );
  });
});
