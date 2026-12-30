// Served instead of the one in utoipa-swagger-ui, which can't be given a requestInterceptor.
window.onload = function() {
  window.ui = SwaggerUIBundle({
    dom_id: "#swagger-ui",
    // http://, even when the page is anttp://: Swagger UI only resolves the $refs of an OpenAPI 3.1
    // document loaded over http(s), and shows every referenced schema as "string" otherwise (see
    // chromium-anttp#6)
    url: "http://v1.rest.api/api-docs/openapi.json",
    deepLinking: true,
    // the online validator would send the document's URL to swagger.io
    validatorUrl: "none",
    layout: "StandaloneLayout",
    presets: [
      SwaggerUIBundle.presets.apis,
      SwaggerUIStandalonePreset
    ],
    plugins: [
      SwaggerUIBundle.plugins.DownloadUrl
    ],
    // Swagger UI calls the API with the scheme of the document, not of the page. chromium-anttp only
    // asks the user about a refused write if it was sent to anttp://
    requestInterceptor: function(request) {
      if (!request.loadSpec) {
        request.url = request.url.replace(/^http:(?=\/\/v1\.rest\.api\/)/, window.location.protocol);
      }
      return request;
    },
    // show the request from before the interceptor, as curl doesn't support anttp://
    showMutatedRequest: false
  });
};
