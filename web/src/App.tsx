import React from 'react';
import { AppShell } from './components/AppShell';
import { BattlePage } from './pages/BattlePage';
import { SandboxPage } from './pages/SandboxPage';
import { TimelinePage } from './pages/TimelinePage';
import { UploadPage } from './pages/UploadPage';
import { WorkspaceProvider, useWorkspace } from './state/workspace';

const PageSwitch: React.FC = () => {
  const { route } = useWorkspace();
  if (route === 'timeline') return <TimelinePage />;
  if (route === 'battle') return <BattlePage />;
  if (route === 'sandbox') return <SandboxPage />;
  return <UploadPage />;
};

export const App: React.FC = () => {
  return (
    <WorkspaceProvider>
      <AppShell>
        <PageSwitch />
      </AppShell>
    </WorkspaceProvider>
  );
};

export default App;
