export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.hostname === "www.cass-tool.com") {
      url.hostname = "cass-tool.com";
      return Response.redirect(url.href, 308);
    }
    return env.ASSETS.fetch(request);
  },
};
