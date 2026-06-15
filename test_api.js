const https = require('https');
https.get('https://unpkg.com/@tauri-apps/api@2.0.0-rc.3/webview/index.js', (res) => {
  let data = '';
  res.on('data', chunk => data += chunk);
  res.on('end', () => {
    if (data.includes('onDragDropEvent')) console.log('onDragDropEvent found in webview');
    else console.log('not in webview');
  });
});
https.get('https://unpkg.com/@tauri-apps/api@2.0.0-rc.3/window/index.js', (res) => {
  let data = '';
  res.on('data', chunk => data += chunk);
  res.on('end', () => {
    if (data.includes('onDragDropEvent')) console.log('onDragDropEvent found in window');
    else console.log('not in window');
  });
});
https.get('https://unpkg.com/@tauri-apps/api@2.0.0/webview/index.js', (res) => {
  let data = '';
  res.on('data', chunk => data += chunk);
  res.on('end', () => {
    if (data.includes('onDragDropEvent')) console.log('onDragDropEvent found in webview 2.0.0');
    else console.log('not in webview 2.0.0');
  });
});
https.get('https://unpkg.com/@tauri-apps/api@2.0.0/window/index.js', (res) => {
  let data = '';
  res.on('data', chunk => data += chunk);
  res.on('end', () => {
    if (data.includes('onDragDropEvent')) console.log('onDragDropEvent found in window 2.0.0');
    else console.log('not in window 2.0.0');
  });
});
