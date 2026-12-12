import React from 'react';
import ReactDOM from 'react-dom/client';
import { ListenerApp } from './ListenerApp';
import './listen.css';

ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
  <React.StrictMode>
    <ListenerApp />
  </React.StrictMode>
);
