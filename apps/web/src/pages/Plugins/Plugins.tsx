import { useMemo } from 'react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { SectionPage } from './components/shell/SectionPage';
import { PLUGINS_SHELL, type PageShell } from './components/shell/sections';

/**
 * /plugins — "Extensions": what I installed.
 *
 * The sections that extend what the agent can do — plugins, skills, subagents,
 * page plugins — beside the brokerages it signs in with and the vault they read
 * from. A skill or connector enabled here reaches every workspace of the user
 * unless its row is scoped down; connectors themselves are hosted by `/apps`
 * now (see `PLUGINS_SHELL`), and a link that still names them is redirected
 * there by the app shell rather than answered here.
 *
 * The page frame is `SectionPage`'s, shared with `/apps`; this names the shell
 * it draws and nothing else. The shell's section list is read here so a
 * deployment that defers brokerages (`features.brokerages === false`) hides its
 * rail entry, its deep links and therefore the 501 it would ask for.
 */
function Plugins() {
  const brokerages = useFeatureEnabled('brokerages');
  const shell = useMemo<PageShell>(() => (brokerages
    ? PLUGINS_SHELL
    : {
      ...PLUGINS_SHELL,
      sections: PLUGINS_SHELL.sections.filter((section) => section !== 'brokerages'),
      groups: PLUGINS_SHELL.groups.map((group) => ({
        ...group,
        sections: group.sections.filter((section) => section !== 'brokerages'),
      })),
    }), [brokerages]);
  return <SectionPage shell={shell} />;
}

export default Plugins;
