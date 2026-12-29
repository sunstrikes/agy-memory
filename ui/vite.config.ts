import { defineConfig, type Plugin } from 'vite';
import { viteSingleFile } from 'vite-plugin-singlefile';

/** Trim indentation inside minified JS template literals (HTML markup) with zero runtime cost. */
function trimTemplateHtmlIndent(): Plugin {
  return {
    name: 'trim-template-html-indent',
    renderChunk(code) {
      return {
        code: code
          .replace(/\n[ \t]+/g, '\n')
          .replace(/>\n+(?=<)/g, '>')
          .replace(/`\n(?=<)/g, '`')
          .replace(/>\n`/g, '>`'),
        map: null,
      };
    },
  };
}

/**
 * Place inline `<style>` in `<head>` and inline `<script type="module">` at the
 * end of `<body>` so the browser paints the pre-rendered themed shell immediately
 * before parsing/compiling JS (eliminating blank-screen flash on first cold open).
 */
function reorderSingleFileTags(): Plugin {
  return {
    name: 'reorder-singlefile-tags',
    enforce: 'post',
    generateBundle(_options, bundle) {
      for (const item of Object.values(bundle)) {
        if (item.type !== 'asset' || !item.fileName.endsWith('.html') || typeof item.source !== 'string') {
          continue;
        }
        let html = item.source;
        const styles: string[] = [];
        html = html.replace(/<style\b[^>]*>[\s\S]*?<\/style>/g, (m) => {
          styles.push(m.replace(/\s+(?:rel="stylesheet"|crossorigin(?:="[^"]*")?)/g, ''));
          return '';
        });
        const scripts: string[] = [];
        html = html.replace(/<script\b[^>]*>[\s\S]*?<\/script>/g, (m) => {
          scripts.push(m.replace(/\s+crossorigin(?:="[^"]*")?/g, ''));
          return '';
        });
        if (styles.length > 0) {
          html = html.replace('</head>', `${styles.join('')}</head>`);
        }
        if (scripts.length > 0) {
          html = html.replace('</body>', `${scripts.join('')}</body>`);
        }
        html = html.replace(/\n[ \t]+/g, '\n').replace(/>\n+(?=<)/g, '>');
        item.source = html;
      }
    },
  };
}

export default defineConfig({
  plugins: [trimTemplateHtmlIndent(), viteSingleFile(), reorderSingleFileTags()],
  esbuild: {
    legalComments: 'none',
  },
  build: {
    target: 'es2022',
    minify: 'esbuild',
    cssMinify: true,
    modulePreload: false,
    assetsInlineLimit: 100000000,
    rollupOptions: {
      output: {
        inlineDynamicImports: true,
      },
    },
  },
});
