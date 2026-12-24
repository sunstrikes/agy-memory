import { defineConfig, type Plugin } from 'vite';
import { viteSingleFile } from 'vite-plugin-singlefile';

/** Trim indentation inside minified JS template literals (HTML markup) with zero runtime cost. */
function trimTemplateHtmlIndent(): Plugin {
  return {
    name: 'trim-template-html-indent',
    renderChunk(code) {
      return {
        code: code.replace(/\n[ \t]+/g, '\n').replace(/>\n+(?=<(?:div|\/div|tr|\/tr|td|\/td|th|\/th|thead|\/thead|tbody|\/tbody|table|\/table|section|\/section|aside|\/aside|header|\/header|nav|\/nav|main|\/main|ul|\/ul|li|\/li|h[1-4]|\/h[1-4]|option|\/option|select|\/select|label|\/label)\b)/g, '>'),
        map: null,
      };
    },
  };
}

export default defineConfig({
  plugins: [trimTemplateHtmlIndent(), viteSingleFile()],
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
