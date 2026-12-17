'use strict'

// Some compatibility routes have side effects even with GET. Keep this
// viewer read-only and never submit a local server's schema to a validator.
SwaggerUIBundle({
  dom_id: '#swagger-ui',
  url: '/swagger/doc.json',
  deepLinking: true,
  filter: true,
  docExpansion: 'list',
  defaultModelsExpandDepth: -1,
  supportedSubmitMethods: [],
  validatorUrl: null,
  queryConfigEnabled: false,
  syntaxHighlight: { activated: false }
})
