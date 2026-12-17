import Gio from 'gi://Gio';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

// Installed and kept up to date by hakod (Top bar page). Modules are imported
// with an mtime query so a re-enable after hakod rewrites them picks up the
// new code; GNOME Shell would otherwise reuse its ES-module cache.
export default class HakoTopbarExtension extends Extension {
    async enable() {
        this._disabled = false;
        const stamp = ['services.js', 'island.js'].map(name => {
            const info = this.dir.get_child(name).query_info(
                'time::modified,time::modified-usec', Gio.FileQueryInfoFlags.NONE, null);
            return `${info.get_attribute_uint64('time::modified')}${info.get_attribute_uint32('time::modified-usec')}`;
        }).join('-');
        const load = name => import(`${this.dir.get_child(name).get_uri()}?v=${stamp}`);
        const [services, island] = await Promise.all([load('services.js'), load('island.js')]);
        // disable() may have run while the imports were pending.
        if (this._disabled)
            return;
        this._island = new island.Island({services});
        this._island.enable();
    }

    disable() {
        this._disabled = true;
        this._island?.disable();
        this._island = null;
    }
}
