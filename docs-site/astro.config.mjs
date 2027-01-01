// @ts-check
import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import starlightLinksValidator from "starlight-links-validator";
import starlightOpenAPI, { openAPISidebarGroups } from "starlight-openapi";

// Served by GitHub Pages at the custom domain, from the root: https://openoms.dev/
export default defineConfig({
  site: "https://openoms.dev",
  integrations: [
    starlight({
      title: "OpenOMS",
      description: "An open source multi-client order management system.",
      logo: { src: "../brand/logo.svg", alt: "OpenOMS" },
      favicon: "/favicon.svg",
      social: [{ icon: "github", label: "GitHub", href: "https://github.com/maxkuttner/openoms" }],
      editLink: { baseUrl: "https://github.com/maxkuttner/openoms/edit/main/docs-site/" },
      customCss: ["@fontsource-variable/geist", "@fontsource-variable/geist-mono", "./src/styles/theme.css"],
      components: { Header: "./src/components/Header.astro", Hero: "./src/components/Hero.astro" },
      plugins: [
        // Generated from the committed spec — never hand-written, so it cannot
        // drift from the server (the_committed_openapi_spec_is_current keeps
        // docs/openapi.json itself in step with the code).
        // .generated/openapi.json is docs/openapi.json plus cURL, Python and Rust
        // samples per operation (scripts/openapi-samples.mjs, run by prebuild).
        starlightOpenAPI([{ base: "api", schema: "./.generated/openapi.json", sidebar: { label: "API Reference" } }]),
        // Generated API pages are invisible to the validator; test/dist.test.mjs
        // checks links into them against the built files instead.
        starlightLinksValidator({ exclude: ["/api", "/api/**", "/diagrams/**"] }),
      ],
      sidebar: [
        {
          label: "Getting Started",
          items: [
            "getting-started/installation",
            "getting-started",
          ],
        },
        {
          label: "Configuration",
          items: ["configuration/reference", "configuration/file-locations", "configuration/login"],
        },
        { label: "Concepts", items: ["concepts/architecture", "concepts/market-data", "concepts/fees", "concepts/base-currency", "concepts/reconciliation"] },
        { label: "Trade", items: ["trade/order-entry", "trade/stop-orders", "trade/strategies", "trade/risk-and-kill", "trade/compliance", "trade/allocations", "trade/algos", "trade/reports", "trade/api"] },
        {
          label: "Integrations",
          items: [
            "integrations/alpaca",
            "integrations/binance",
            "integrations/interactive-brokers",
            "integrations/drop-copy",
            "integrations/bybit",
            "integrations/coinbase",
            "integrations/okx",
            "integrations/hyperliquid",
            "integrations/databento",
          ],
        },
        {
          label: "Operations",
          items: [
            "operations/updating",
            "operations/service",
            "operations/database",
            "operations/master-key-and-backups",
          ],
        },
        { label: "Licensing", slug: "licensing" },
        { label: "Changelog", slug: "changelog" },
        ...openAPISidebarGroups,
      ],
    }),
  ],
});
