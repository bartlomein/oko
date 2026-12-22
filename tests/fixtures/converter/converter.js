/**
 * Rewrites mini-program sources written for one platform so that they
 * build for the others. Used as a step in the package build.
 */
const { Transform } = require('stream')

// What differs between the target platforms.
const TARGETS = {
  weixin: {
    tagPrefix: 'wx:',
    apiObject: 'wx.',
    markupExt: '.wxml',
    styleExt: '.wxss'
  },
  qq: {
    tagPrefix: 'qq:',
    apiObject: 'qq.',
    markupExt: '.qml',
    styleExt: '.qss'
  },
  baidu: {
    tagPrefix: 's-',
    apiObject: 'swan.',
    markupExt: '.swan',
    styleExt: '.css'
  },
  alipay: {
    tagPrefix: 'a:',
    apiObject: 'my.',
    markupExt: '.axml',
    styleExt: '.acss'
  },
  toutiao: {
    tagPrefix: 'tt:',
    apiObject: 'tt.',
    markupExt: '.ttml',
    styleExt: '.ttss'
  }
}
// Option names that Alipay spells differently, by API method.
const ALIPAY_OPTIONS = [
  { method: '.showToast', from: 'title', to: 'content' },
  { method: '.showActionSheet', from: 'itemList', to: 'items' },
  { method: '.setClipboardData', from: 'data', to: 'text' }
]
// Component lifecycle names on Alipay.
const ALIPAY_LIFECYCLE = [
  ['created:', 'didMount:'],
  ['attached:', 'didMount:'],
  ['detached:', 'didUnmount:']
]

/**
 * The text from the bracket at `open` to the bracket that closes it.
 * @param {string} text
 * @param {number} open index of a `(` or a `{`
 */
function balancedSpan (text, open) {
  const opener = text[open]
  const closer = opener === '(' ? ')' : '}'
  let depth = 1
  let at = open + 1
  while (depth > 0 && at < text.length) {
    if (text[at] === opener) depth += 1
    else if (text[at] === closer) depth -= 1
    at += 1
  }
  return text.slice(open, at)
}



/**
 * A stream step that converts each file for `platform`.
 * @param {string} platform a package name such as `mp-alipay`, or `uni-app`
 */
module.exports = function convert (platform) {
  const target = platform === 'uni-app' ? platform : platform.split('-')[1]
  return eachFile(function (file, _encoding, done) {
    if (!file.isBuffer()) {
      done(null, file)
      return
    }
    let text = file.contents.toString()

    if (target === 'uni-app') {
      // uni-app reads component properties straight off the instance.
      if (file.extname === '.js') {
        text = text.replace(/\.properties/g, '')
      }
    } else if (file.extname === '.wxml') {
      // Markup: directives carry the platform's own prefix, and the
      // file takes the platform's own extension.
      text = text.replace(/wx:/g, TARGETS[target].tagPrefix)
      file.extname = TARGETS[target].markupExt

      if (target === 'qq') {
        // Inline script modules are called qs on QQ.
        text = text.replace(/<wxs/g, '<qs').replace(/<\/wxs/g, '</qs')
      } else if (target === 'baidu') {
        // Baidu takes a bare expression in conditions and loops, and
        // wants template data wrapped once more.
        text = text.replace(/s-(if|for)=['"]{{(\S+)}}['"]/g, 's-$1="$2"')
          .replace(/data="(.*?)"/g, 'data="{$1}"')
      } else if (target === 'alipay') {
        // Alipay names events in camel case: bindtap becomes onTap.
        text = text.replace(/longpress/g, 'longTap')
          .replace(/bind([\S])/g, (_, first) => 'on' + first.toUpperCase())
          .replace(/catch([\S])/g, (_, first) => 'catch' + first.toUpperCase())
      }
    } else if (file.extname === '.js') {
      // Scripts: every platform exposes the same API on its own object.
      text = text.replace(/wx\./g, TARGETS[target].apiObject)

      if (target === 'alipay') {
        // Alipay components have no triggerEvent: an event is a callback
        // prop, called only when the parent passed one.
        text = text.replace(/([a-zA-Z0-9._]+).triggerEvent\(['"](\S+?)['"],*/g, function (_, owner, event) {
          const method = `${owner}.props.on${event[0].toUpperCase()}${event.slice(1)}`
          return `${method}&&${method}(`
        })
        for (const rule of ALIPAY_OPTIONS) {
          text = renameOption(text, rule)
        }
        if (text.includes('Component({')) {
          for (const [from, to] of ALIPAY_LIFECYCLE) {
            text = text.replace(from, to)
          }
          // Alipay declares props as plain defaults, so each declared
          // property is reduced to the default value it would have had.
          const start = text.indexOf('{', text.indexOf('properties:'))
          if (start !== -1) {
            const declared = balancedSpan(text, start)
            const defaults = []
            const entry = /([A-Za-z_$][\w$]*)\s*:\s*(\{[^{}]*\}|String|Boolean|Number|Object|Array|null)/g
            let found = entry.exec(declared.slice(1, -1))
            while (found) {
              const [, name, spec] = found
              let fallback = 'null'
              if (spec === 'String') {
                fallback = '""'
              } else if (spec === 'Boolean') {
                fallback = '!1'
              } else if (spec === 'Number') {
                fallback = '0'
              } else if (spec === 'Object') {
                fallback = '{}'
              } else if (spec === 'Array') {
                fallback = '[]'
              } else if (spec.startsWith('{')) {
                const given = /value\s*:\s*([^,}]+)/.exec(spec)
                const typed = /type\s*:\s*(String|Boolean|Number|Object|Array)/.exec(spec)
                if (given) {
                  const value = given[1].trim()
                  if (value === 'true') {
                    fallback = '!0'
                  } else if (value === 'false') {
                    fallback = '!1'
                  } else {
                    fallback = value
                  }
                } else if (typed) {
                  const byType = {
                    String: '""',
                    Boolean: '!1',
                    Number: '0',
                    Object: '{}',
                    Array: '[]'
                  }
                  fallback = byType[typed[1]]
                }
              }
              defaults.push(`${name}:${fallback}`)
              found = entry.exec(declared.slice(1, -1))
            }
            const replacement = `{${defaults.join(',')}}`
            text = text.slice(0, start) + replacement + text.slice(start + declared.length)
          }
        }
        text = text.replace(/properties/g, 'props')
          .replace(/\.setNavigationBarTitle/g, '.setNavigationBar')
      } else {
        text = text.replace(/\.properties/g, '.data')
      }
    } else if (file.extname === '.wxss') {
      file.extname = TARGETS[target].styleExt
    }
    file.contents = Buffer.from(text)
    done(null, file)
  })
}

/**
 * A stream step that hands every file object to `handle`.
 * @param {function(object, string, function): void} handle
 */
function eachFile (handle) {
  return new Transform({ objectMode: true, transform: handle })
}

/**
 * Renames one option inside every call of `method`.
 * @param {string} text
 * @param {{method: string, from: string, to: string}} rule
 */
function renameOption (text, rule) {
  let at = text.indexOf(rule.method)
  while (at !== -1) {
    const open = at + rule.method.length
    const call = balancedSpan(text, open)
    text = text.slice(0, open) + call.replace(rule.from, rule.to) + text.slice(open + call.length)
    at = text.indexOf(rule.method, open)
  }
  return text
}
