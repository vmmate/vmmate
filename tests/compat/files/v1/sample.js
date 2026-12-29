const os = require('os');
console.log('COMPATV1', process.version, os.platform(), [1,2,3].map(x => x * 2).join(','));
