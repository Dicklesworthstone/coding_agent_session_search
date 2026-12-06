// out/_headers caches /assets/* and /fonts/* for a year, and Cloudflare applies its rules to 404s too. A miss there
// (say, a new file asked of a server still on the previous deploy) must not be kept, or that reader's demos would
// stay broken for a year: an error with a long cache lifetime goes out as no-store. 304s and 200s pass untouched.
const LONG = /\bimmutable\b|max-age=[1-9]/;

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.hostname === "www.cass-tool.com") {
      url.hostname = "cass-tool.com";
      return Response.redirect(url.href, 308);
    }
    const response = await env.ASSETS.fetch(request);
    if (response.status < 400 || !LONG.test(response.headers.get("Cache-Control") ?? "")) return response;
    const uncached = new Response(response.body, response);
    uncached.headers.set("Cache-Control", "no-store");
    return uncached;
  },
};
