// js_shim/isolated_layout.js: isolated world だけに足す `getBoundingClientRect`・`getComputedStyle`・`isConnected`・`scrollX`・
// `scrollY`・`documentElement` の `scrollWidth`・`scrollHeight`（ビヘイビア CDP-8・SEC-2・#1790・#1839。
// 設計 docs/design/cdp-element-screenshot.md「ページ内の API」）。
//
// 役割: 要素の文書順番号をネイティブ関数 `__fandheLayout` へ渡し、写しの実測値を返す。測れないとき・断るときは例外。
// 呼び出し元: core の `script_context`（isolated world の評価環境だけ）。dom.js の後に 1 回だけ評価する。
// 未実装（REPAIR-3）: 擬似要素・`display` / `visibility` / `cursor` 以外のプロパティ・CSSOM の変更（`insertRule` など）の反映。
(function (global) {
    'use strict';

    var native = global.__fandheLayout;
    var identity = global.__fandheDomIdentity;
    delete global.__fandheLayout;

    function read(element, what) {
        return native(identity.orderOf(element), what).split('\n');
    }

    function define(target, name, value) {
        Object.defineProperty(target, name, {
            value: value,
            writable: true,
            configurable: true,
            enumerable: true
        });
    }

    define(global.Element.prototype, 'getBoundingClientRect', function getBoundingClientRect() {
        var v = read(this, 'rect').map(Number);
        return {
            x: v[0],
            y: v[1],
            width: v[2],
            height: v[3],
            top: v[1],
            right: v[0] + v[2],
            bottom: v[1] + v[3],
            left: v[0]
        };
    });

    define(global, 'getComputedStyle', function getComputedStyle(element, pseudo) {
        if (pseudo) {
            throw new TypeError('getComputedStyle for pseudo-elements is not supported');
        }
        var v = read(element, 'style');
        // 測れない値は空で届く。作らずに undefined にする。
        return {
            display: v[0] || undefined,
            visibility: v[1] || undefined,
            cursor: v[2] || undefined
        };
    });

    // 操作側が、測る前に要素が文書の中にあるかを見る。
    Object.defineProperty(global.Node.prototype, 'isConnected', {
        get: function isConnected() {
            var node = this;
            while (node && node !== global.document) {
                node = node.parentNode;
            }
            return Boolean(node);
        },
        configurable: true,
        enumerable: true
    });

    // 写しを動かした位置（動かす口は `DOM.scrollIntoViewIfNeeded` だけ）。
    ['scrollX', 'scrollY'].forEach(function (name, axis) {
        Object.defineProperty(global, name, {
            get: function () {
                return Number(native(0, 'scroll').split('\n')[axis]);
            },
            configurable: true,
            enumerable: true
        });
    });

    // 写しの文書の大きさ（Puppeteer の fullPage が測る）。`documentElement` だけに答え、ほかの要素と測れないときは
    // undefined（代わりの値で埋めない。決定記録 2026-12-09-document-size-exception）。
    ['scrollWidth', 'scrollHeight'].forEach(function (name, axis) {
        Object.defineProperty(global.Element.prototype, name, {
            get: function () {
                if (this !== global.document.documentElement) {
                    return undefined;
                }
                var v;
                try {
                    v = read(this, 'size')[axis];
                } catch (e) {
                    return undefined;
                }
                return v ? Number(v) : undefined;
            },
            configurable: true,
            enumerable: true
        });
    });
})(globalThis);
