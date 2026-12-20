import { basename } from 'node:path';

// Raw Playwright errors may contain form values, request headers or mailbox data.
export default class StagingReporter {
  onBegin(_config, suite) {
    console.log(`Staging black-box suite, ${suite.allTests().length} cases`);
  }

  onTestEnd(test, result) {
    const project = test.parent.project()?.name;
    console.log(`[${project}] ${result.status.toUpperCase()} ${test.title}`);
    for (const error of result.errors) {
      const { file, line } = error.location ?? test.location;
      console.log(`  ${basename(file)}:${line}`);
    }
  }

  onError() {
    console.error('Staging Playwright runner failed.');
  }
}
